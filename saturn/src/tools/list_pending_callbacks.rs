//! list_pending_callbacks tool — show callbacks the caller owes or is waiting on.
//!
//! Surfaces both directions symmetrically so the tool result matches the ping
//! payload (`src/dispatcher/ping.rs`): outbound (you're waiting on these) +
//! inbound (you owe responses for these). Agents read the ping and expect this
//! tool to show the same shape — making it outbound-only created the appearance
//! of "missing" callbacks.

use super::{ToolContext, ToolResult};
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

pub async fn exec(ctx: &ToolContext<'_>, _args: &Value) -> ToolResult {
    let outbound = match db::list_outbound_pending_callbacks(ctx.pool, ctx.agent_id).await {
        Ok(rows) => rows,
        Err(e) => return ToolResult::Error(format!("Failed to list outbound callbacks: {}", e)),
    };
    let inbound = match db::list_inbound_pending_obligations(ctx.pool, ctx.agent_id).await {
        Ok(rows) => rows,
        Err(e) => return ToolResult::Error(format!("Failed to list inbound obligations: {}", e)),
    };

    let outbound_json: Vec<Value> = outbound
        .into_iter()
        .map(|c| {
            let to_agent = match (&c.to_agent_id, &c.to_agent_title, &c.to_agent_status) {
                (Some(id), title, status) => json!({
                    "id": id,
                    "title": title.clone().unwrap_or_else(|| "unknown".to_string()),
                    "status": status.clone().unwrap_or_else(|| "unknown".to_string()),
                }),
                _ => Value::Null,
            };
            let response_status = if c.response_queued {
                "response_queued_in_inbox"
            } else {
                "waiting"
            };
            // A batched ask_user stores its questions in `sub_questions` (scalar
            // `question` is NULL); surface them so the asker sees its own batch
            // instead of `question: null`.
            let sub_questions = c
                .sub_questions
                .as_ref()
                .map(|subs| serde_json::to_value(subs).unwrap_or(Value::Null));
            json!({
                "callback_id": c.id,
                "to_agent": to_agent,
                "created_at": c.created_at,
                "expected_wait_secs": c.expected_wait_secs,
                "last_pinged_at": c.last_pinged_at,
                "question": c.question,
                "sub_questions": sub_questions,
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
                    "title": title.clone().unwrap_or_else(|| "unknown".to_string()),
                }),
                _ => Value::Null,
            };
            json!({
                "callback_id": c.id,
                "from_agent": from_agent,
                "created_at": c.created_at,
                "expected_wait_secs": c.expected_wait_secs,
                "last_pinged_at": c.last_pinged_at,
                "question": c.question,
            })
        })
        .collect();

    ToolResult::Success(json!({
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
