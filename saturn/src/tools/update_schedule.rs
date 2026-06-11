//! `update_schedule` agent tool.
//!
//! Mutates a schedule integration's `cron`, `message`, and/or `enabled`
//! fields. Cron changes are validated up front and `next_fire_at` is
//! recomputed atomically. Auth: caller must be the creator OR currently
//! attached as a target.

use super::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};
use super::{ToolContext, ToolResult};
use crate::db;
use crate::events::{self, IntegrationActor, SystemEvent};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let integration_id = match args.get("integration_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return ToolResult::Error("Missing or empty 'integration_id'".into()),
    };
    let new_cron = args.get("cron").and_then(|v| v.as_str());
    let new_message = args.get("message").and_then(|v| v.as_str());
    let new_enabled = args.get("enabled").and_then(|v| v.as_bool());
    let new_ephemeral = args.get("ephemeral").and_then(|v| v.as_bool());

    if new_cron.is_none()
        && new_message.is_none()
        && new_enabled.is_none()
        && new_ephemeral.is_none()
    {
        return ToolResult::Error(
            "Nothing to update: pass at least one of cron, message, enabled, ephemeral".into(),
        );
    }

    // Look up the integration + verify it's a schedule.
    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => return ToolResult::Error(format!("Schedule '{}' not found", integration_id)),
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if integration.kind != "schedule" {
        return ToolResult::Error(format!(
            "Integration '{}' is kind '{}', not 'schedule'",
            integration_id, integration.kind
        ));
    }

    // One-shot schedules are immutable — they fire once and disappear, so
    // partial mutation is rarely meaningful and easy to misuse. The clean
    // path is delete + recreate.
    if is_oneshot_schedule(&integration) {
        return ToolResult::Error(format!(
            "Schedule '{}' is one-shot — it fires once and is auto-deleted, so it can't be updated. \
             Call delete_schedule then create_schedule to change it.",
            integration_id
        ));
    }

    // Auth: caller must be creator OR attached.
    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    // Validate the new cron up front so we never persist a row whose cron
    // is unparseable. Compute the new next_fire_at while we're at it.
    let now_secs = chrono::Utc::now().timestamp();
    let next_fire_at = if let Some(c) = new_cron {
        match scheduler::compute_next_fire_at(c, now_secs) {
            Ok(t) => Some(t),
            Err(e) => return ToolResult::Error(format!("Invalid cron expression: {}", e)),
        }
    } else {
        None
    };

    // Build the new config JSON, merging the partial update on top of existing.
    let mut config = integration.config.clone();
    let obj = match config.as_object_mut() {
        Some(o) => o,
        None => {
            return ToolResult::Error(
                "Existing schedule config is not a JSON object — cannot update".into(),
            )
        }
    };
    let mut fields_changed: Vec<String> = Vec::new();
    if let Some(c) = new_cron {
        obj.insert("cron".into(), json!(c));
        fields_changed.push("cron".into());
    }
    if let Some(m) = new_message {
        obj.insert("message".into(), json!(m));
        fields_changed.push("message".into());
    }
    if let Some(e) = new_enabled {
        obj.insert("enabled".into(), json!(e));
        fields_changed.push("enabled".into());
    }
    if let Some(e) = new_ephemeral {
        obj.insert("ephemeral".into(), json!(e));
        fields_changed.push("ephemeral".into());
    }

    let config_str = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return ToolResult::Error(format!("Failed to serialize config: {}", e)),
    };

    if let Err(e) =
        db::update_integration(ctx.pool, integration_id, None, Some(&config_str), None).await
    {
        return ToolResult::Error(format!("Failed to update schedule: {}", e));
    }

    // If cron changed, reseed next_fire_at. This is a separate UPDATE rather
    // than a transaction; the scheduler tick re-reads on every cycle so a
    // microsecond-window where config and next_fire_at disagree is harmless.
    if let Some(t) = next_fire_at {
        if let Err(e) = db::set_integration_next_fire_at(ctx.pool, integration_id, t).await {
            return ToolResult::Error(format!(
                "Config updated but failed to reseed next_fire_at: {}",
                e
            ));
        }
    }

    let target_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;
    events::emit(
        ctx.events,
        SystemEvent::IntegrationUpdated {
            id: integration_id.to_string(),
            agent_id: target_agent_id,
            kind: "schedule".to_string(),
            fields_changed: fields_changed.clone(),
            by: IntegrationActor::Agent(ctx.agent_id.to_string()),
        },
    );

    ToolResult::Success(json!({
        "status": "updated",
        "integration_id": integration_id,
        "fields_changed": fields_changed,
        "next_fire_at": next_fire_at,
    }))
}

/// True if the integration is a one-shot schedule (`config.oneshot == true`).
/// One-shot schedules can't be updated — `update_schedule` rejects with a
/// delete-and-recreate hint.
pub fn is_oneshot_schedule(integration: &db::Integration) -> bool {
    ScheduleView::from_config(&integration.config)
        .map(|v| v.oneshot)
        .unwrap_or(false)
}
