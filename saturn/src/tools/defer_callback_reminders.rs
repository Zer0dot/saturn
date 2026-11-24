use super::{target_ref, ToolContext, ToolResult};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("defer_callback_reminders")
        .with_description(
            "Defer an owned pending callback's reminders without fulfillment or budget extension.",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "callback_id": { "type": "string", "description": target_ref::CALLBACK_ID_HELP },
                "defer_for_secs": {
                    "type": "integer", "minimum": 0,
                    "description": "Seconds from now: positive replaces the durable deadline; 0 clears early. No automatic renewal. Expiry uses current reminder eligibility, without replay."
                }
            },
            "required": ["callback_id", "defer_for_secs"],
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(callback_id) = args.get("callback_id").and_then(Value::as_str) else {
        return ToolResult::Error("Missing 'callback_id'".into());
    };
    let Some(seconds) = args.get("defer_for_secs").and_then(Value::as_u64) else {
        return ToolResult::Error("defer_for_secs must be a nonnegative integer".into());
    };
    let callback_id =
        match target_ref::resolve_callback_id(ctx.pool, ctx.agent_id, callback_id).await {
            Ok(id) => id,
            Err(err) => return ToolResult::Error(err),
        };
    match db::defer_callback_reminders(ctx.pool, ctx.agent_id, &callback_id, seconds).await {
        Ok(deadline) => ToolResult::Success(json!({
            "callback_id": callback_id,
            "status": "pending",
            "reminder_deferred_until": deadline,
        })),
        Err(e) => ToolResult::Error(e.to_string()),
    }
}
