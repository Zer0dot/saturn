//! Persistent scheduler for `kind = 'schedule'` integrations.
//!
//! Runs as a tick from the dispatcher's main loop. State lives in
//! `integrations.next_fire_at` / `last_fire_at`, so survival across restarts
//! is automatic — there is no in-memory queue.
//!
//! On each tick:
//! 1. Find schedules with `next_fire_at <= now`.
//! 2. Skip rows whose `config.enabled` is false (kept in JSON to stay
//!    consistent with the `ScheduleConfig` shape exposed via the REST API).
//! 3. For each agent connected via `agent_integrations`, enqueue a System
//!    message carrying the schedule's `message` payload.
//! 4. Recompute `next_fire_at` from the cron expression, advance both
//!    timestamps atomically, and emit `TriggerFired`.
//!
//! **Cron flavor.** Uses the `cron` crate, which expects 6 or 7 whitespace-
//! separated fields: `sec min hour day-of-month month day-of-week [year]`.
//! Standard 5-field POSIX cron expressions are NOT accepted — agents who try
//! `0 9 * * *` will hit a parse error from `compute_next_fire_at`.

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

/// System-prompt addendum injected into every ephemeral schedule fork as a
/// `from_label='system'` history row. Distinct from `ask_agent`'s
/// `FORK_GUIDANCE` because the dispatch contract differs: schedule forks
/// process a scheduled trigger (not an asker's question) and the summary
/// they send back lands on the SSE wire / visualizer rather than as a
/// callback response to another agent.
const SCHEDULE_FORK_GUIDANCE: &str = "You are an ephemeral schedule fork. \
    You will process one scheduled trigger and then terminate. Resolve your \
    spawn callback via `send_message(callback_id=<id>, message=<summary>)` \
    when your work is complete — the summary lands on the SSE wire and the \
    visualizer for operator visibility. Any agents you spawn cascade-terminate \
    with you.";

pub struct ScheduleView {
    pub oneshot: bool,
    pub cron: Option<String>,
    pub fire_at: Option<i64>,
    pub message: String,
    pub enabled: bool,
    /// When true, fires spawn ephemeral forks of each target instead of
    /// waking the target with a Priority message. Default true: most
    /// schedules are dispatchable tasks whose outcome shouldn't bloat the
    /// target's permanent history. Opt-out via `ephemeral: false` for
    /// schedules whose work IS part of the target's ongoing record
    /// (weekly planning, review compilations).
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
/// Returns the epoch seconds of the next match, or an error string on
/// parse failure or when the iterator is empty (which should not happen
/// for any legal cron expression).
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

/// Run one scheduler tick. Returns the number of schedules that fired.
/// Errors during a single schedule's processing are logged and skipped so
/// one bad row can't take down the whole tick.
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

/// What to do with a schedule's row after the tick touches it. Decided up
/// front (before enqueueing) so a recurring cron that fails to recompute
/// can't busy-loop, and so every exit path applies the same finalizer.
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

/// Process one due schedule. Returns `Ok(true)` when at least one message was
/// enqueued, `Ok(false)` when the schedule was due but skipped (disabled or
/// no connected agents), or `Err` for unrecoverable issues.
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

    // Decide the post-tick action up front. For recurring, this also surfaces
    // a bad cron expression *before* we enqueue (so we can't busy-loop on
    // duplicate fires).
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

    // Resolve target agents: every agent currently connected via
    // agent_integrations gets a fire. Orphan schedule (none attached) still
    // gets the post-action applied so we don't busy-loop on it.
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

    // Emit a single TriggerFired carrying one of the recipient agent_ids; if
    // multiple, the SSE event names the first and the per-recipient detail
    // is visible via the `message.sent` events emitted above.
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
/// target and signal their interrupt channels. Today's pre-ephemeral behavior.
/// Returns the list of agent ids that received a message (used for the single
/// `TriggerFired` SSE emit at the call site).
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

/// Ephemeral fire path: for each non-terminated target, spawn a one-turn
/// ephemeral fork that inherits the target's history, system_prompt, model,
/// and attached integrations. The fork processes the schedule's trigger
/// payload via its spawn callback; the target's permanent history is
/// untouched and no interrupt signal is sent. Mirrors `ask_agent::setup_fork`
/// with `asker = MessageSender::System`.
///
/// Per-target failures are logged + skipped so one bad target can't take down
/// the whole fire.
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

/// Per-target ephemeral spawn. Returns the fork's id on success. On any
/// post-creation failure, terminates the partially-set-up fork to prevent
/// an immortal orphan.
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

    // Best-effort setup: any failure past this point requires cleaning up
    // the partially-created fork via lifecycle::terminate (matches
    // ask_agent's rollback shape).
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
    // System-marker row: distinct wording from ask_agent's FORK_GUIDANCE so
    // the model knows it's processing a scheduled trigger (not answering an
    // asker's question). Accepted ~200-token cache divergence per spec.
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(SCHEDULE_FORK_GUIDANCE),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("system marker insert failed: {}", e))?;

    // Spawn callback: system-asker. Fork's auto_terminate_after_callback
    // hook fires on resolve (fulfilled OR failed).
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
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    // Queue the trigger as a CallbackRequest. Payload follows the same
    // build_trigger_prefix shape as the priority path so NORMS routing
    // sees identical markers.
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

    // Emit the same SSE event triple ask_agent emits, with system-asker
    // shape: from = "system" on CallbackCreated, sender = System on
    // MessageSent. NO interrupt::signal — target is untouched.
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
    // Discovery shape for the visualizer's "asked" tab on the target's
    // panel. Mirrors `AgentAskAgent` / `UserAskAgent` so all forked work
    // against this target — agent-asked, user-asked, schedule-fired —
    // agglomerates under one tab. The eventual `CallbackFulfilled` carries
    // the response payload, keyed by `callback_id`.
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
