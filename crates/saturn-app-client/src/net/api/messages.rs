use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, BASE_URL};
use crate::models::InboxMessage;

pub async fn fetch_inbox(agent_id: &str) -> Result<Vec<InboxMessage>, String> {
    let url = format!("{BASE_URL}/agents/{agent_id}/inbox?include_processed=true");
    web_sys::console::log_1(&format!("[fetch_inbox] GET {url}").into());

    let resp = get(&url)
        .send()
        .await
        .map_err(|e| format!("fetch_inbox request failed: {e}"))?;

    if !resp.ok() {
        let msg = format!("fetch_inbox returned status {}", resp.status());
        web_sys::console::warn_1(&msg.clone().into());
        return Err(msg);
    }

    let text = resp
        .text()
        .await
        .map_err(|e| format!("fetch_inbox read body failed: {e}"))?;

    let msgs = serde_json::from_str::<Vec<InboxMessage>>(&text).map_err(|e| {
        let msg = format!("fetch_inbox parse failed: {e}");
        web_sys::console::warn_1(&msg.clone().into());
        msg
    })?;

    web_sys::console::log_1(
        &format!("[fetch_inbox] {} items ({} bytes)", msgs.len(), text.len()).into(),
    );

    Ok(msgs)
}

pub async fn send_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
) -> Result<(), String> {
    let body = if attachments.is_empty() {
        serde_json::json!({ "payload": payload })
    } else {
        serde_json::json!({ "payload": payload, "attachments": attachments })
    };
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/inbox")),
        Some(&body),
        "send_message",
        false,
    )
    .await
}

pub async fn send_priority_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> Result<(), String> {
    let mut body = serde_json::json!({ "payload": payload });
    if !attachments.is_empty() {
        body["attachments"] = serde_json::json!(attachments);
    }
    if let Some(cid) = callback_id {
        body["callback_id"] = serde_json::json!(cid);
    }
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/priority")),
        Some(&body),
        "send_priority",
        false,
    )
    .await
}

/// Response shape for `POST /agents/{id}/inbox/clear`. Saturn drains every
/// unprocessed message in one call; cascade per row matches single-delete
/// (linked callback fails → asker notified → `auto_terminate_after_callback`
/// fires on ephemeral askers).
#[derive(Debug, Deserialize)]
pub struct ClearInboxResponse {
    pub deleted: u32,
    pub callbacks_failed: u32,
    pub auto_terminated_forks: u32,
}

/// Idempotent on empty inbox (returns all zeros). Already-processed messages
/// are not affected. Saturn silently skips rows that complete processing
/// between fetch and per-row delete — partial completion under concurrent
/// load is normal and does NOT 409.
pub async fn clear_inbox(agent_id: &str) -> Result<ClearInboxResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/inbox/clear")),
        None,
        "clear_inbox",
        false,
    )
    .await
}

pub async fn delete_message(agent_id: &str, msg_id: &str) -> Result<(), String> {
    api_call_unit(
        delete(&format!("{BASE_URL}/agents/{agent_id}/inbox/{msg_id}")),
        None,
        "delete_message",
        false,
    )
    .await
}
