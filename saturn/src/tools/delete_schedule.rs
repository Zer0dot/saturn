//! `delete_schedule` agent tool.
//!
//! Detaches the caller; if no agents remain attached, deletes the
//! integration row too. Auth: creator or currently-attached only.

use super::{ToolContext, ToolResult};
use crate::tools::integration_auth::{
    delete_integration_generic, purge_pending_trigger_messages, DeleteCopy,
};
use genai::chat::Tool;
use serde_json::{json, Map, Value};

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
    let copy = DeleteCopy {
        noun: "Schedule",
        noun_lower: "schedule",
        note_detached: "You are no longer attached. The schedule continues to fire for other agents still attached.",
        note_deleted_last: "Schedule deleted (you were the last agent attached).",
        note_deleted_creator_orphan: "Schedule deleted (you were the creator; you weren't attached but no one else was either).",
        detach_extra: Map::new(),
    };
    delete_integration_generic(ctx, args, "schedule", &copy, |integration| {
        let pool = ctx.pool;
        async move {
            purge_pending_trigger_messages(pool, "schedule", &integration.id).await;
            Map::new()
        }
    })
    .await
}
