//! `update_schedule` agent tool.
//!
//! Mutates a schedule's `cron`/`message`/`enabled`; cron is validated up
//! front and `next_fire_at` recomputed. Auth: creator or attached target.

use super::integration_auth::require_integration_owner_or_attached;
use super::integration_update::{apply_fields, emit_updated, fetch};
use super::{Args, ToolContext, ToolOut};
use crate::db;
use crate::scheduler::{self, ScheduleView};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("update_schedule")
        .with_description(
            "Update a schedule integration. Pass `integration_id` plus any subset of \
             `cron`, `message`, `enabled`, `ephemeral`. Cron changes are validated and \
             reschedule the next fire automatically. `ephemeral` toggles apply from the \
             next fire onward. You must be the schedule's creator OR currently attached \
             as a target (use list_schedules to confirm). \
             \
             IMPORTANT: `message` is the entire prompt the recipient sees on each fire — \
             Saturn adds no preamble. Write it as a self-contained instruction (caller, action, \
             opt-out), not a label.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "The schedule's integration ID (from list_schedules or create_schedule)."
                },
                "cron": {
                    "type": "string",
                    "description": "New 6-field cron expression (sec min hour dom month dow), evaluated in UTC. If the user said a local time, call `get_timezone(<user>)` first and convert. Optional."
                },
                "message": {
                    "type": "string",
                    "description": "Replacement message — the ENTIRE prompt the recipient sees on each fire. Saturn adds no automatic preamble; a short label is NOT enough. See create_schedule's message description. Optional."
                },
                "enabled": {
                    "type": "boolean",
                    "description": "Pause or resume the schedule. Disabled schedules still advance their next_fire_at to avoid busy-looping. Optional."
                },
                "ephemeral": {
                    "type": "boolean",
                    "description": "Toggle whether each fire spawns a fork (true; default) or wakes the target with a Priority message (false). Change applies from the next fire onward. See create_schedule for the heuristic on when each is appropriate. Optional."
                }
            },
            "required": ["integration_id"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let integration_id = args.nonempty_str("integration_id")?;
    let cron = args.opt_str("cron");
    let fields = [
        ("cron", cron.map(Value::from)),
        ("message", args.opt_str("message").map(Value::from)),
        ("enabled", args.opt_bool("enabled").map(Value::from)),
        ("ephemeral", args.opt_bool("ephemeral").map(Value::from)),
    ];
    if fields.iter().all(|(_, value)| value.is_none()) {
        return Err(
            "Nothing to update: pass at least one of cron, message, enabled, ephemeral".into(),
        );
    }

    let integration = fetch(ctx, integration_id, "schedule", "Schedule").await?;
    // One-shot schedules are immutable — the clean path is delete + recreate.
    if is_oneshot_schedule(&integration) {
        return Err(format!(
            "Schedule '{}' is one-shot — it fires once and is auto-deleted, so it can't be updated. \
             Call delete_schedule then create_schedule to change it.",
            integration_id
        )
        .into());
    }
    require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await?;

    let now = chrono::Utc::now().timestamp();
    let next_fire_at = cron
        .map(|cron| scheduler::compute_next_fire_at(cron, now))
        .transpose()
        .map_err(|e| format!("Invalid cron expression: {}", e))?;

    let mut config = integration.config.clone();
    let obj = config
        .as_object_mut()
        .ok_or("Existing schedule config is not a JSON object — cannot update")?;
    let fields_changed = apply_fields(obj, fields);
    let config_str =
        serde_json::to_string(&config).map_err(|e| format!("Failed to serialize config: {}", e))?;
    db::update_integration(ctx.pool, integration_id, None, Some(&config_str), None)
        .await
        .map_err(|e| format!("Failed to update schedule: {}", e))?;

    // Separate UPDATE, not a transaction: scheduler re-reads every tick, so a
    // brief config/next_fire_at mismatch window is harmless.
    if let Some(t) = next_fire_at {
        db::set_integration_next_fire_at(ctx.pool, integration_id, t)
            .await
            .map_err(|e| format!("Config updated but failed to reseed next_fire_at: {}", e))?;
    }

    emit_updated(ctx, &integration, &fields_changed).await;
    Ok(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
        "next_fire_at": next_fire_at,
    }))
}

/// True if the integration is a one-shot schedule (`config.oneshot == true`).
pub fn is_oneshot_schedule(integration: &db::Integration) -> bool {
    ScheduleView::from_config(&integration.config).is_ok_and(|v| v.oneshot)
}
