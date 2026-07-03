//! Persistent scheduler for `kind = 'schedule'` integrations, ticked from the
//! dispatcher loop. State lives in `integrations.next_fire_at`/`last_fire_at`
//! — no in-memory queue, survives restarts automatically.
//!
//! Per tick: fire due enabled schedules, recompute `next_fire_at`, emit
//! `TriggerFired`. `cron` crate wants 6-7 fields; 5-field POSIX cron fails to parse.

use std::str::FromStr;

use chrono::{TimeZone, Utc};
use cron::Schedule;
use serde_json::Value;
use tokio::sync::broadcast;
use tracing::{debug, warn};

use crate::config::WorkspaceConfig;
use crate::db::{self, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use genai::chat::{ChatMessage, ChatRole, MessageContent};

// Distinct from ask_agent's guidance (not a question); lives in fork_guidance, strip-out.
use crate::fork_guidance::SCHEDULE_FORK_GUIDANCE;

pub struct ScheduleView {
    pub oneshot: bool,
    pub cron: Option<String>,
    pub fire_at: Option<i64>,
    pub message: String,
    pub enabled: bool,
    /// When true, fires spawn ephemeral forks instead of a Priority message.
    /// Default true — most schedule outcomes shouldn't bloat permanent history;
    /// set false when the work IS part of the target's ongoing record.
    pub ephemeral: bool,
}

impl ScheduleView {
    pub fn from_config(config: &Value) -> Result<Self, String> {
        let message = config
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "config.message missing".to_string())?
            .to_string();
        let oneshot = config
            .get("oneshot")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cron = config
            .get("cron")
            .and_then(|v| v.as_str())
            .map(String::from);
        let fire_at = config.get("fire_at").and_then(|v| v.as_i64());
        let enabled = if oneshot {
            true
        } else {
            config
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        };
        let ephemeral = config
            .get("ephemeral")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        Ok(Self {
            oneshot,
            cron,
            fire_at,
            message,
            enabled,
            ephemeral,
        })
    }
}

/// Compute the next fire-time after `now_secs` for a cron expression.
/// Errors on parse failure or an empty iterator (shouldn't happen for a legal expression).
pub fn compute_next_fire_at(cron_expr: &str, now_secs: i64) -> Result<i64, String> {
    let schedule = Schedule::from_str(cron_expr)
        .map_err(|e| format!("invalid cron expression '{}': {}", cron_expr, e))?;
    let after = Utc
        .timestamp_opt(now_secs, 0)
        .single()
        .ok_or_else(|| format!("invalid timestamp {}", now_secs))?;
    let next = schedule
        .after(&after)
        .next()
        .ok_or_else(|| format!("cron expression '{}' has no future fire times", cron_expr))?;
    Ok(next.timestamp())
}

/// Run one scheduler tick; returns the number of schedules fired. Errors in
/// a single schedule are logged + skipped so one bad row can't take down the tick.
pub async fn tick(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
) -> Result<usize, sqlx::Error> {
    let now_secs = chrono::Utc::now().timestamp();
    let due = db::list_due_schedules(pool, now_secs).await?;
    if due.is_empty() {
        return Ok(0);
    }

    let mut fired = 0usize;
    for schedule in due {
        match fire_schedule(pool, events, interrupt_map, workspace, &schedule, now_secs).await {
            Ok(true) => fired += 1,
            Ok(false) => {} // disabled or no target — silently skipped
            Err(e) => warn!(
                integration_id = %schedule.id,
                error = %e,
                "scheduler: failed to fire schedule, will retry next tick"
            ),
        }
    }
    Ok(fired)
}

/// What to do with a schedule's row post-tick. Decided up front (before
/// enqueueing) so a bad cron can't busy-loop; every exit path applies the same finalizer.
enum PostTickAction {
    /// Recurring schedule: advance `last_fire_at` + `next_fire_at`.
    Advance { next_fire_at: i64 },
    /// One-shot schedule: delete the integration row (cascades agent_integrations).
    Delete,
}

async fn apply_post_tick_action(
    pool: &SqlitePool,
    integration_id: &str,
    now_secs: i64,
    action: &PostTickAction,
) -> Result<(), String> {
    match action {
        PostTickAction::Advance { next_fire_at } => {
            db::advance_schedule_fire(pool, integration_id, now_secs, *next_fire_at)
                .await
                .map_err(|e| format!("advance failed: {}", e))
        }
        PostTickAction::Delete => db::delete_integration(pool, integration_id)
            .await
            .map(|_| ())
            .map_err(|e| format!("oneshot delete failed: {}", e)),
    }
}

/// Process one due schedule. `Ok(true)` = message enqueued; `Ok(false)` = due
/// but skipped (disabled or no connected agents); `Err` = unrecoverable.
async fn fire_schedule(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    schedule: &db::Integration,
    now_secs: i64,
) -> Result<bool, String> {
    let view = ScheduleView::from_config(&schedule.config)
        .map_err(|e| format!("config parse failed: {}", e))?;
    let oneshot = view.oneshot;
    let message_payload = view.message;
    let enabled = view.enabled;

    // Decided up front so a bad cron expr surfaces before we enqueue, avoiding a busy-loop.
    let post_action = if oneshot {
        PostTickAction::Delete
    } else {
        let cron_expr = view
            .cron
            .as_deref()
            .ok_or_else(|| "config.cron missing on recurring schedule".to_string())?;
        let next_fire_at = compute_next_fire_at(cron_expr, now_secs)
            .map_err(|e| format!("cron recompute failed: {}", e))?;
        PostTickAction::Advance { next_fire_at }
    };

    if !enabled {
        apply_post_tick_action(pool, &schedule.id, now_secs, &post_action).await?;
        debug!(integration_id = %schedule.id, "scheduler: schedule is disabled, advancing");
        return Ok(false);
    }

    // Every connected agent fires; orphan schedules still get post-action to avoid a loop.
    let targets = db::get_agents_for_integration(pool, &schedule.id)
        .await
        .map_err(|e| format!("failed to resolve targets: {}", e))?;

    if targets.is_empty() {
        apply_post_tick_action(pool, &schedule.id, now_secs, &post_action).await?;
        debug!(integration_id = %schedule.id, "scheduler: no connected agents");
        return Ok(false);
    }

    let delivered_to: Vec<String> = if view.ephemeral {
        fire_as_ephemeral_forks(
            pool,
            events,
            interrupt_map,
            workspace,
            schedule,
            &message_payload,
            &targets,
        )
        .await
    } else {
        fire_as_priority(
            pool,
            events,
            interrupt_map,
            schedule,
            &message_payload,
            &targets,
        )
        .await
    };

    apply_post_tick_action(pool, &schedule.id, now_secs, &post_action).await?;

    if delivered_to.is_empty() {
        return Ok(false);
    }

    // Single TriggerFired names the first recipient; detail is in message.sent events.
    let preview = if message_payload.len() > 80 {
        let boundary = message_payload
            .char_indices()
            .nth(80)
            .map(|(i, _)| i)
            .unwrap_or(message_payload.len());
        format!("{}…", &message_payload[..boundary])
    } else {
        message_payload.clone()
    };
    events::emit(
        events,
        SystemEvent::TriggerFired {
            integration_id: schedule.id.clone(),
            agent_id: delivered_to[0].clone(),
            kind: schedule.kind.clone(),
            at: now_secs,
            message_preview: preview,
        },
    );
    Ok(true)
}

/// Persistent fire path: enqueue a `Priority` message for each non-terminated
/// target + signal its interrupt channel; returns ids for the caller's `TriggerFired` emit.
async fn fire_as_priority(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    schedule: &db::Integration,
    message_payload: &str,
    targets: &[db::Agent],
) -> Vec<String> {
    let sender = MessageSender::System;
    let mut delivered_to: Vec<String> = Vec::with_capacity(targets.len());
    for target in targets {
        if matches!(target.status, db::AgentStatus::Terminated) {
            continue;
        }
        let mut payload = events::build_trigger_prefix(&schedule.kind, &schedule.id);
        payload.push_str(message_payload);
        match db::create_message(
            pool,
            &sender,
            &target.id,
            MessageType::Priority,
            None, // no workstream — triggers cross workstreams
            &payload,
            None,
            None,
        )
        .await
        {
            Ok(msg) => {
                events::emit(
                    events,
                    SystemEvent::MessageSent {
                        id: msg.id,
                        sender: sender.clone(),
                        to: target.id.clone(),
                        msg_type: MessageType::Priority.as_str().to_string(),
                        payload: msg.payload,
                        created_at: msg.created_at,
                        workstream: None,
                        attachments: vec![],
                    },
                );
                crate::interrupt::signal(
                    interrupt_map,
                    &target.id,
                    crate::interrupt::InterruptCause::PriorityMessage,
                );
                delivered_to.push(target.id.clone());
            }
            Err(e) => warn!(
                integration_id = %schedule.id,
                target_id = %target.id,
                error = %e,
                "scheduler: failed to enqueue trigger message"
            ),
        }
    }
    delivered_to
}

/// Ephemeral fire path: spawns a one-turn fork per target inheriting
/// history/prompt/model/integrations; delivers via spawn callback (history
/// untouched, no interrupt). Mirrors `ask_agent::setup_fork` with `asker = System`.
async fn fire_as_ephemeral_forks(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    schedule: &db::Integration,
    message_payload: &str,
    targets: &[db::Agent],
) -> Vec<String> {
    let mut delivered_to: Vec<String> = Vec::with_capacity(targets.len());
    for target in targets {
        if matches!(target.status, db::AgentStatus::Terminated) {
            continue;
        }
        match spawn_ephemeral_fork_for_schedule(
            pool,
            events,
            interrupt_map,
            workspace,
            schedule,
            message_payload,
            target,
        )
        .await
        {
            Ok(fork_id) => delivered_to.push(fork_id),
            Err(e) => warn!(
                integration_id = %schedule.id,
                target_id = %target.id,
                error = %e,
                "scheduler: failed to spawn ephemeral fork for schedule fire"
            ),
        }
    }
    delivered_to
}

/// Per-target ephemeral spawn; returns the fork id on success. Any
/// post-creation failure terminates the partial fork to prevent an immortal orphan.
async fn spawn_ephemeral_fork_for_schedule(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
    schedule: &db::Integration,
    message_payload: &str,
    target: &db::Agent,
) -> Result<String, String> {
    let snapshot_rowid = db::get_latest_history_rowid(pool, &target.id)
        .await
        .map_err(|e| format!("snapshot rowid read failed: {}", e))?;

    let fork = db::create_ephemeral_agent(
        pool,
        &target.title,
        target.role.as_deref(),
        target.parent_id.as_deref(),
        target.system_prompt.as_deref(),
        target.model.as_deref(),
        target.reasoning_effort.as_deref(),
        target.workstream.as_deref(),
        &target.id,
        snapshot_rowid,
    )
    .await
    .map_err(|e| format!("create_ephemeral_agent failed: {}", e))?;

    // Best-effort: failures past here clean up the partial fork via lifecycle::terminate.
    let setup = setup_schedule_fork(pool, events, schedule, message_payload, &fork, target).await;
    match setup {
        Ok(()) => Ok(fork.id),
        Err(err_msg) => {
            if let Err(e) = crate::lifecycle::terminate(
                pool,
                events,
                workspace,
                interrupt_map,
                &fork.id,
                "ephemeral_setup_failed",
            )
            .await
            {
                warn!(
                    fork_id = %fork.id,
                    cleanup_error = %e,
                    "scheduler: failed to clean up partial ephemeral fork"
                );
            }
            Err(err_msg)
        }
    }
}

async fn setup_schedule_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    schedule: &db::Integration,
    message_payload: &str,
    fork: &db::Agent,
    target: &db::Agent,
) -> Result<(), String> {
    // System-marker row: distinct from FORK_GUIDANCE — signals trigger, not question.
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(SCHEDULE_FORK_GUIDANCE),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("system marker insert failed: {}", e))?;

    // Spawn callback: system-asker; auto_terminate_after_callback fires on any resolve.
    let callback = db::create_callback(
        pool,
        &MessageSender::System,
        Some(&fork.id),
        60, // expected_wait_secs — surfaces in list_pending_callbacks for visibility
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    // Same build_trigger_prefix shape as priority path — routing sees identical markers.
    let mut payload = events::build_trigger_prefix(&schedule.kind, &schedule.id);
    payload.push_str(message_payload);

    let sender = MessageSender::System;
    let msg = db::create_message(
        pool,
        &sender,
        &fork.id,
        MessageType::CallbackRequest,
        None,
        &payload,
        Some(&callback.id),
        None,
    )
    .await
    .map_err(|e| format!("create_message failed: {}", e))?;

    // Same SSE triple as ask_agent (CallbackCreated from="system", MessageSent
    // sender=System); no interrupt::signal.
    events::emit(
        events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: "system".to_string(),
            to: fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender,
            to: fork.id.clone(),
            workstream: None,
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            payload,
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    // Mirrors AgentAskAgent/UserAskAgent so forked work agglomerates under the
    // visualizer's "asked" tab; CallbackFulfilled carries response keyed by callback_id.
    events::emit(
        events,
        SystemEvent::ScheduleFireForked {
            schedule_id: schedule.id.clone(),
            target_id: target.id.clone(),
            fork_id: fork.id.clone(),
            callback_id: callback.id.clone(),
            message: message_payload.to_string(),
        },
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_six_field_cron() {
        // Every minute at second 0
        let next = compute_next_fire_at("0 * * * * *", 0).unwrap();
        assert!(next > 0);
        assert!(
            next <= 60,
            "next fire of '0 * * * * *' from epoch should be within 60s"
        );
    }

    #[test]
    fn rejects_invalid_cron() {
        let err = compute_next_fire_at("not-a-cron", 0).unwrap_err();
        assert!(err.contains("invalid cron"));
    }

    #[test]
    fn rejects_five_field_posix_cron() {
        // 5-field POSIX cron should fail — the cron crate wants 6 or 7 fields.
        let err = compute_next_fire_at("0 9 * * *", 0).unwrap_err();
        assert!(err.contains("invalid cron"));
    }

    #[test]
    fn next_fire_strictly_after_now() {
        let now = 1_700_000_000i64;
        let next = compute_next_fire_at("0 0 12 * * *", now).unwrap();
        assert!(next > now, "next fire must be strictly after `now`");
    }
}
