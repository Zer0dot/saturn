//! `list_pending_callbacks` tool — callbacks the caller owes or awaits.
//!
//! Must mirror the ping payload shape (`src/dispatcher/ping.rs`): outbound
//! (you're waiting) + inbound (you owe a response).

use super::{ToolContext, ToolOut};
use crate::db;
use genai::chat::Tool;
use serde_json::{json, Value};

pub fn tool() -> Tool {
    Tool::new("list_pending_callbacks")
        .with_description(
            "Use only in response to a callback ping that names specific IDs. The dispatcher pings you when an obligation is at risk; do not call between pings. \
             Returns both directions: `outbound` (callbacks you are waiting on — each entry includes the target agent's id/title/status, or null if targeted at the user via ask_user; plus a `response_status` field — `waiting` means no reply yet, `response_queued_in_inbox` means the responder already replied and the message is queued in your inbox for a subsequent turn, do NOT respawn) and `inbound_obligations` (callbacks others are waiting on YOU to fulfill — respond with send_message(callback_id=...)).",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, _args: &Value) -> ToolOut {
    let outbound = db::list_outbound_pending_callbacks(ctx.pool, ctx.agent_id)
        .await
        .map_err(|e| format!("Failed to list outbound callbacks: {e}"))?;
    let inbound = db::list_inbound_pending_obligations(ctx.pool, ctx.agent_id)
        .await
        .map_err(|e| format!("Failed to list inbound obligations: {e}"))?;

    let outbound_json: Vec<Value> = outbound
        .into_iter()
        .map(|c| {
            let to_agent = match (&c.to_agent_id, &c.to_agent_title, &c.to_agent_status) {
                (Some(id), title, status) => json!({
                    "id": id,
                    "title": title.as_deref().unwrap_or("unknown"),
                    "status": status.as_deref().unwrap_or("unknown"),
                }),
                _ => Value::Null,
            };
            let response_status = if c.response_queued {
                "response_queued_in_inbox"
            } else {
                "waiting"
            };
            json!({
                "callback_id": c.id,
                "to_agent": to_agent,
                "created_at": c.created_at,
                "expected_wait_secs": c.expected_wait_secs,
                "last_pinged_at": c.last_pinged_at,
                "question": c.question,
                // Batched ask_user has `sub_questions` and a NULL question.
                "sub_questions": c.sub_questions,
                "response_status": response_status,
            })
        })
        .collect();

    let inbound_json: Vec<Value> = inbound
        .into_iter()
        .map(|c| {
            let from_agent = match (&c.from_agent_id, &c.from_agent_title) {
                (Some(id), title) => json!({
                    "id": id,
                    "title": title.as_deref().unwrap_or("unknown"),
                }),
                _ => Value::Null,
            };
            json!({
                "callback_id": c.id,
                "from_agent": from_agent,
                "created_at": c.created_at,
                "expected_wait_secs": c.expected_wait_secs,
                "last_pinged_at": c.last_pinged_at,
                "reminder_deferred_until": c.reminder_deferred_until,
                "question": c.question,
            })
        })
        .collect();

    Ok(json!({
        "status": "success",
        "outbound": {
            "count": outbound_json.len(),
            "callbacks": outbound_json,
        },
        "inbound_obligations": {
            "count": inbound_json.len(),
            "callbacks": inbound_json,
        },
        "hint": "Outbound = you're waiting on these. Inbound = you owe responses for these (use send_message with the given callback_id to fulfill). An outbound entry with response_status=response_queued_in_inbox means the responder already replied — the message is sitting in your inbox and will arrive on a subsequent turn (one message processed per turn). Do NOT respawn for those.",
    }))
}
