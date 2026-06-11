//! `delete_schedule` agent tool.
//!
//! Detaches the caller from a schedule. If no other agents remain attached,
//! the integration row is also removed (matching the standard
//! detach-vs-delete semantics). Auth: caller must be the creator OR
//! currently attached.

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, require_integration_owner_or_attached,
};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("delete_schedule")
        .with_description(
            "Remove yourself from a schedule. If no other agents are attached after you \
             detach, the schedule is fully deleted. If other agents are still attached, \
             the schedule continues to fire for them — only your hook is severed. \
             Auth: you must be the creator OR currently attached.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "The schedule's integration ID (from list_schedules)."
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

    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    // Compute the event's agent_id BEFORE the detach so we still have it
    // when the row is gone.
    let event_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;

    let outcome =
        match db::detach_or_delete_integration(ctx.pool, ctx.agent_id, integration_id).await {
            Ok(o) => o,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

    let actor = IntegrationActor::Agent(ctx.agent_id.to_string());

    // Caller wasn't attached but is the creator — go through the full delete
    // path so creators can clean up schedules they targeted at someone else.
    if outcome == DetachOutcome::NotAttached {
        if integration.created_by_kind == "agent" && integration.created_by_id == ctx.agent_id {
            match db::delete_integration(ctx.pool, integration_id).await {
                Ok(true) => {
                    purge_pending_trigger_messages(ctx.pool, integration_id).await;
                    events::emit(
                        ctx.events,
                        SystemEvent::IntegrationDeleted {
                            id: integration_id.to_string(),
                            agent_id: event_agent_id,
                            kind: "schedule".to_string(),
                            by: actor,
                        },
                    );
                    return ToolResult::Success(json!({
                        "status": "deleted",
                        "integration_id": integration_id,
                        "note": "Schedule deleted (you were the creator; you weren't attached but no one else was either).",
                    }));
                }
                Ok(false) => {
                    return ToolResult::Error(format!(
                        "Schedule '{}' could not be deleted (already gone?)",
                        integration_id
                    ))
                }
                Err(e) => return ToolResult::Error(format!("DB error during delete: {}", e)),
            }
        }
        return ToolResult::Error(format!(
            "You are not attached to schedule '{}' and not the creator.",
            integration_id
        ));
    }

    match outcome {
        DetachOutcome::Detached => {
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDetached {
                    id: integration_id.to_string(),
                    agent_id: ctx.agent_id.to_string(),
                    kind: "schedule".to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(json!({
                "status": "detached",
                "integration_id": integration_id,
                "note": "You are no longer attached. The schedule continues to fire for other agents still attached.",
            }))
        }
        DetachOutcome::DetachedAndDeleted => {
            purge_pending_trigger_messages(ctx.pool, integration_id).await;
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDeleted {
                    id: integration_id.to_string(),
                    agent_id: event_agent_id,
                    kind: "schedule".to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(json!({
                "status": "deleted",
                "integration_id": integration_id,
                "note": "Schedule deleted (you were the last agent attached).",
            }))
        }
        DetachOutcome::NotAttached => unreachable!("handled above"),
    }
}

/// Best-effort purge of unprocessed `[trigger:schedule:<id>]` messages
/// in any agent's inbox. Without this, a deleted schedule's already-
/// queued fires keep landing on the agent's next dispatch — same class
/// of bug as `delete_watcher`. Already-processed history rows stay.
async fn purge_pending_trigger_messages(pool: &sqlx::SqlitePool, integration_id: &str) {
    match db::delete_pending_trigger_messages(pool, "schedule", integration_id).await {
        Ok(n) if n > 0 => tracing::info!(
            integration_id = %integration_id,
            purged = n,
            "delete_schedule: purged pending inbox messages"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            integration_id = %integration_id,
            error = %e,
            "delete_schedule: failed to purge pending inbox messages (best effort)"
        ),
    }
}
