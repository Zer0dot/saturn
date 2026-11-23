use serde::Deserialize;

use super::{api_call, api_call_unit, delete, get, post, BASE_URL};
use crate::models::InboxMessage;

pub async fn fetch_inbox(agent_id: &str) -> Result<Vec<InboxMessage>, String> {
    api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/inbox?include_processed=true"
        )),
        None,
        "fetch_inbox",
        false,
    )
    .await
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

pub async fn decline_credential(agent_id: &str, callback_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!(
            "{BASE_URL}/agents/{agent_id}/callbacks/{callback_id}/decline-credential"
        )),
        None,
        "decline_credential",
        false,
    )
    .await
}

/// Response for `POST /agents/{id}/inbox/clear`. Per-row cascade matches
/// single-delete: linked callback fails → asker notified → ephemeral askers
/// auto-terminate.
#[derive(Debug, Deserialize)]
pub struct ClearInboxResponse {
    pub deleted: u32,
    pub callbacks_failed: u32,
    pub auto_terminated_forks: u32,
}

/// Idempotent on empty inbox (all zeros); processed messages untouched. Rows
/// that finish processing mid-drain are silently skipped — partial completion
/// under concurrent load is normal and does NOT 409.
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
