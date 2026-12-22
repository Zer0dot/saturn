//! Scheduler for `kind = 'schedule'` integrations, ticked from the dispatcher.
//! State lives in `integrations.next_fire_at`/`last_fire_at`, so it survives
//! restarts. The `cron` crate wants 6-7 fields; 5-field POSIX cron fails.

use std::str::FromStr;

use chrono::{TimeZone, Utc};
use cron::Schedule;
use serde_json::Value;
use tokio::sync::broadcast;
use tracing::{debug, warn};

use crate::config::WorkspaceConfig;
use crate::db::{self, MessageSender, MessageType, SqlitePool};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::Args;
use crate::trigger_fork::{spawn_trigger_fork, TriggerForkContext};

pub struct ScheduleView {
    pub oneshot: bool,
    pub cron: Option<String>,
    pub fire_at: Option<i64>,
    pub message: String,
    pub enabled: bool,
    /// Fires spawn ephemeral forks instead of an urgent System message.
    pub ephemeral: bool,
}

impl ScheduleView {
    pub fn from_config(config: &Value) -> Result<Self, String> {
        let oneshot = config.bool_or("oneshot", false);
        Ok(Self {
            oneshot,
            cron: config.opt_str("cron").map(String::from),
            fire_at: config.opt_i64("fire_at"),
            message: config
                .opt_str("message")
                .ok_or("config.message missing")?
                .to_string(),
            enabled: oneshot || config.bool_or("enabled", true),
            ephemeral: config.bool_or("ephemeral", true),
        })
    }
}

/// The next fire time strictly after `now_secs`.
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

/// Run one scheduler tick; returns the number of schedules fired. A failing
/// schedule is logged and retried next tick.
pub async fn tick(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    workspace: &WorkspaceConfig,
) -> Result<usize, sqlx::Error> {
    let now_secs = chrono::Utc::now().timestamp();
    let mut fired = 0usize;
    for schedule in db::list_due_schedules(pool, now_secs).await? {
        match fire_schedule(pool, events, interrupt_map, workspace, &schedule, now_secs).await {
            Ok(true) => fired += 1,
            Ok(false) => {}
            Err(e) => warn!(
                integration_id = %schedule.id,
                error = %e,
                "scheduler: failed to fire schedule, will retry next tick"
            ),
        }
    }
    Ok(fired)
}

/// Advances a recurring schedule to `next_fire_at`, or deletes a one-shot
/// (`None`), notifying even when it was disabled or undelivered.
async fn finish_fire(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    schedule: &db::Integration,
    now_secs: i64,
    next_fire_at: Option<i64>,
) -> Result<(), String> {
    if let Some(next_fire_at) = next_fire_at {
        return db::advance_schedule_fire(pool, &schedule.id, now_secs, next_fire_at)
            .await
            .map_err(|e| format!("advance failed: {}", e));
    }
    // With no agents attached, no transcript can show the row.
    let targets = db::get_agents_for_integration(pool, &schedule.id)
        .await
        .map_err(|e| format!("failed to resolve expiring schedule targets: {e}"))?;
    let deleted = db::delete_integration(pool, &schedule.id)
        .await
        .map_err(|e| format!("oneshot delete failed: {e}"))?;
    if let (true, Some(target)) = (deleted, targets.first()) {
        events::emit(
            events,
            SystemEvent::IntegrationDeleted {
                id: schedule.id.clone(),
                agent_id: target.id.clone(),
                kind: schedule.kind.clone(),
                by: IntegrationActor::System,
            },
        );
    }
    Ok(())
}

/// `Ok(true)` when delivered; `Ok(false)` when disabled, unattached or every
/// delivery failed.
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

    // Decided before delivery so a bad cron expression cannot busy-loop.
    let next_fire_at = if view.oneshot {
        None
    } else {
        let cron_expr = view
            .cron
            .as_deref()
            .ok_or_else(|| "config.cron missing on recurring schedule".to_string())?;
        let next = compute_next_fire_at(cron_expr, now_secs)
            .map_err(|e| format!("cron recompute failed: {}", e))?;
        Some(next)
    };

    if !view.enabled {
        finish_fire(pool, events, schedule, now_secs, next_fire_at).await?;
        debug!(integration_id = %schedule.id, "scheduler: schedule is disabled, advancing");
        return Ok(false);
    }

    let targets = db::get_agents_for_integration(pool, &schedule.id)
        .await
        .map_err(|e| format!("failed to resolve targets: {}", e))?;
    if targets.is_empty() {
        finish_fire(pool, events, schedule, now_secs, next_fire_at).await?;
        debug!(integration_id = %schedule.id, "scheduler: no connected agents");
        return Ok(false);
    }

    let mut delivered_to = Vec::with_capacity(targets.len());
    for target in &targets {
        if target.status == db::AgentStatus::Terminated {
            continue;
        }
        if view.ephemeral {
            let ctx = TriggerForkContext {
                pool,
                events,
                interrupt_map,
                workspace,
            };
            let msg = &view.message;
            match spawn_trigger_fork(ctx, schedule, msg, msg, target).await {
                Ok(fork_id) => delivered_to.push(fork_id),
                Err(e) => warn!(
                    integration_id = %schedule.id,
                    target_id = %target.id,
                    error = %e,
                    "scheduler: failed to spawn ephemeral fork for schedule fire"
                ),
            }
        } else {
            match enqueue_priority(pool, events, interrupt_map, schedule, &view.message, target)
                .await
            {
                Ok(()) => delivered_to.push(target.id.clone()),
                Err(e) => warn!(
                    integration_id = %schedule.id,
                    target_id = %target.id,
                    error = %e,
                    "scheduler: failed to enqueue trigger message"
                ),
            }
        }
    }

    finish_fire(pool, events, schedule, now_secs, next_fire_at).await?;
    let Some(first) = delivered_to.into_iter().next() else {
        return Ok(false);
    };
    // One TriggerFired names the first recipient; message.sent has the rest.
    events::emit(
        events,
        SystemEvent::TriggerFired {
            integration_id: schedule.id.clone(),
            agent_id: first,
            kind: schedule.kind.clone(),
            at: now_secs,
            message_preview: crate::util::truncate(&view.message, 80),
        },
    );
    Ok(true)
}

/// Queues the prefixed message as an urgent System message, which crosses
/// workstreams, and interrupts the target.
async fn enqueue_priority(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &crate::InterruptMap,
    schedule: &db::Integration,
    message: &str,
    target: &db::Agent,
) -> Result<(), sqlx::Error> {
    let mut payload = events::build_trigger_prefix(&schedule.kind, &schedule.id);
    payload.push_str(message);
    let msg = db::create_message(
        pool,
        db::NewMessage {
            msg_type: MessageType::System,
            urgency: db::Urgency::Priority,
            ..db::NewMessage::new(&MessageSender::System, &target.id, &payload)
        },
    )
    .await?;
    events::emit_message_sent(events, &msg);
    crate::interrupt::signal(
        interrupt_map,
        &target.id,
        crate::interrupt::InterruptCause::PriorityMessage,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schedule_view_defaults_and_requires_a_string_message() {
        let cases = [
            (
                json!({"message": "m", "oneshot": true, "enabled": false}),
                true,
            ),
            (json!({"message": "m", "enabled": false}), false),
            (json!({"message": "m", "enabled": "no"}), true),
        ];
        for (config, enabled) in cases {
            let view = ScheduleView::from_config(&config).unwrap();
            assert_eq!(view.enabled, enabled, "{config}");
        }
        for config in [json!({"cron": "0 * * * * *"}), json!({"message": 7})] {
            let err = ScheduleView::from_config(&config).err();
            assert_eq!(err.as_deref(), Some("config.message missing"), "{config}");
        }
    }

    #[test]
    fn parses_six_field_cron() {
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
