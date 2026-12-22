use super::{target_ref, Args, ToolContext, ToolOut};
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolOut {
    let callback_id = args.req_str("callback_id")?;
    let seconds = args
        .opt_u64("defer_for_secs")
        .ok_or("defer_for_secs must be a nonnegative integer")?;
    let callback_id = target_ref::resolve_callback_id(ctx.pool, ctx.agent_id, callback_id).await?;
    let deadline = db::defer_callback_reminders(ctx.pool, ctx.agent_id, &callback_id, seconds)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "callback_id": callback_id,
        "status": "pending",
        "reminder_deferred_until": deadline,
    }))
}
