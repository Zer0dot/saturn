//! `delete_watcher` agent tool.
//!
//! Detaches the caller; if no agents remain attached, deletes the
//! integration row too (mirrors `delete_schedule`). An in-flight poll is
//! cancelled (`WatcherRuntime::cancel`) so its subprocess tree is reaped
//! immediately, rather than staying alive up to `timeout_seconds`.

use super::{ToolContext, ToolResult};
use crate::db::{self, DetachOutcome};
use crate::events::{self, IntegrationActor, SystemEvent};
use crate::tools::integration_auth::{
    integration_target_for_event, parse_integration_id_arg, purge_pending_trigger_messages,
    reap_unreferenced_credentials_for_integration, require_integration_owner_or_attached,
    require_kind,
};
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("delete_watcher")
        .with_description(
            "Remove yourself from a watcher. If no other agents are attached after you \
             detach, the watcher is fully deleted. If other agents are still attached, the \
             watcher continues to fire for them — only your hook is severed. Auth: you \
             must be the creator OR currently attached.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "integration_id": {
                    "type": "string",
                    "description": "Watcher's integration ID (from list_watchers)."
                }
            },
            "required": ["integration_id"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let integration_id = match parse_integration_id_arg(args) {
        Ok(id) => id,
        Err(e) => return e,
    };

    let integration = match db::get_integration(ctx.pool, integration_id).await {
        Ok(Some(i)) => i,
        Ok(None) => return ToolResult::Error(format!("Watcher '{}' not found", integration_id)),
        Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
    };
    if let Err(e) = require_kind(&integration, "watcher") {
        return e;
    }

    if let Err(msg) =
        require_integration_owner_or_attached(ctx.pool, ctx.agent_id, &integration).await
    {
        return ToolResult::Error(msg);
    }

    // Compute the event's agent_id BEFORE detach — the row may be gone after.
    let event_agent_id = integration_target_for_event(ctx.pool, ctx.agent_id, &integration).await;

    let outcome =
        match db::detach_or_delete_integration(ctx.pool, ctx.agent_id, integration_id).await {
            Ok(o) => o,
            Err(e) => return ToolResult::Error(format!("DB error: {}", e)),
        };

    let actor = IntegrationActor::Agent(ctx.agent_id.to_string());

    // Creator-but-not-attached: still runs full delete for owner cleanup.
    if outcome == DetachOutcome::NotAttached {
        if integration.created_by_kind == "agent" && integration.created_by_id == ctx.agent_id {
            match db::delete_integration(ctx.pool, integration_id).await {
                Ok(true) => {
                    cleanup_after_delete(ctx, integration_id).await;
                    reap_unreferenced_credentials_for_integration(ctx.pool, &integration).await;
                    events::emit(
                        ctx.events,
                        SystemEvent::IntegrationDeleted {
                            id: integration_id.to_string(),
                            agent_id: event_agent_id,
                            kind: "watcher".to_string(),
                            by: actor,
                        },
                    );
                    return ToolResult::Success(json!({
                        "status": "deleted",
                        "integration_id": integration_id,
                        "note": "Watcher deleted (you were the creator; you weren't attached but no one else was either).",
                    }));
                }
                Ok(false) => {
                    return ToolResult::Error(format!(
                        "Watcher '{}' could not be deleted (already gone?)",
                        integration_id
                    ))
                }
                Err(e) => return ToolResult::Error(format!("DB error during delete: {}", e)),
            }
        }
        return ToolResult::Error(format!(
            "You are not attached to watcher '{}' and not the creator.",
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
                    kind: "watcher".to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(json!({
                "status": "detached",
                "integration_id": integration_id,
                "note": "You are no longer attached. The watcher continues for other agents still attached.",
            }))
        }
        DetachOutcome::DetachedAndDeleted => {
            cleanup_after_delete(ctx, integration_id).await;
            reap_unreferenced_credentials_for_integration(ctx.pool, &integration).await;
            events::emit(
                ctx.events,
                SystemEvent::IntegrationDeleted {
                    id: integration_id.to_string(),
                    agent_id: event_agent_id,
                    kind: "watcher".to_string(),
                    by: actor,
                },
            );
            ToolResult::Success(json!({
                "status": "deleted",
                "integration_id": integration_id,
                "note": "Watcher deleted (you were the last agent attached).",
            }))
        }
        DetachOutcome::NotAttached => unreachable!("handled above"),
    }
}

/// Best-effort post-delete cleanup: cancels poll, purges pending messages, removes
/// overflow file. Failures log+continue -- DB row removal is the source of truth.
async fn cleanup_after_delete(ctx: &ToolContext<'_>, integration_id: &str) {
    ctx.watcher_runtime.cancel(integration_id);

    purge_pending_trigger_messages(ctx.pool, "watcher", integration_id).await;

    let Some(ws) = ctx.workspace_dir else {
        return; // legacy non-isolated mode — no overflow file existed
    };
    let path = ws
        .join(".watcher")
        .join(format!("{}.last_output", integration_id));
    if !path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_file(&path) {
        tracing::warn!(
            integration_id = %integration_id,
            path = %path.display(),
            error = %e,
            "delete_watcher: failed to remove overflow file (best effort)"
        );
    }
}
