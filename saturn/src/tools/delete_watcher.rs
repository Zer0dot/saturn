//! `delete_watcher` agent tool.
//!
//! Detaches the caller; if no agents remain attached, deletes the
//! integration row too (mirrors `delete_schedule`). An in-flight poll is
//! cancelled (`WatcherRuntime::cancel`) so its subprocess tree is reaped
//! immediately, rather than staying alive up to `timeout_seconds`.

use super::{ToolContext, ToolResult};
use crate::tools::integration_auth::{
    delete_integration_generic, purge_pending_trigger_messages,
    reap_unreferenced_credentials_for_integration, DeleteCopy,
};
use genai::chat::Tool;
use serde_json::{json, Map, Value};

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
    let copy = DeleteCopy {
        noun: "Watcher",
        noun_lower: "watcher",
        note_detached: "You are no longer attached. The watcher continues for other agents still attached.",
        note_deleted_last: "Watcher deleted (you were the last agent attached).",
        note_deleted_creator_orphan: "Watcher deleted (you were the creator; you weren't attached but no one else was either).",
        detach_extra: Map::new(),
    };
    delete_integration_generic(ctx, args, "watcher", &copy, |integration| async move {
        cleanup_after_delete(ctx, &integration.id).await;
        reap_unreferenced_credentials_for_integration(ctx.pool, &integration).await;
        Map::new()
    })
    .await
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
    let cleanup_path = path.clone();
    let removed = super::agent_fs::with_agent_fs(ctx.config.bash.user.as_deref(), move || {
        match std::fs::remove_file(cleanup_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })
    .await
    .and_then(|result| result.map_err(|error| error.to_string()));
    if let Err(e) = removed {
        tracing::warn!(integration_id = %integration_id, path = %path.display(), error = %e,
            "delete_watcher: failed to remove worker overflow file (best effort)");
    }
}
