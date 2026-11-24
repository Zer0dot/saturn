use serde::Deserialize;

use super::{api_call, api_call_unit, api_send, delete, get, post, BASE_URL};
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
    post_priority_message(agent_id, payload, attachments, callback_id)
        .await
        .map(|_| ())
}

#[cfg(feature = "ui-production")]
#[derive(Deserialize)]
pub struct AcceptedMessage {
    pub to_agent: String,
    #[serde(flatten)]
    pub message: InboxMessage,
}

#[cfg(feature = "ui-production")]
#[derive(Deserialize)]
struct Reservation {
    pub message_id: String,
}

#[cfg(feature = "ui-production")]
pub async fn reserve_priority(agent: &str, callback: Option<&str>) -> Result<String, String> {
    let body = callback.map_or_else(
        || serde_json::json!({}),
        |id| serde_json::json!({"callback_id": id}),
    );
    let Reservation { message_id } = api_call(
        post(&format!("{BASE_URL}/agents/{agent}/priority/reservations")),
        Some(&body),
        "reserve_priority",
        false,
    )
    .await?;
    if !valid_reservation_id(&message_id) {
        return Err("Invalid message reservation".into());
    }
    Ok(message_id)
}

#[cfg(feature = "ui-production")]
fn valid_reservation_id(id: &str) -> bool {
    id.len() == 36
        && id
            .as_bytes()
            .iter()
            .copied()
            .enumerate()
            .all(|(i, byte)| match i {
                8 | 13 | 18 | 23 => byte == b'-',
                14 => byte == b'4',
                19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
                _ => byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(),
            })
}

#[cfg(feature = "ui-production")]
pub enum ReservedResult {
    Accepted(Box<AcceptedMessage>),
    Rejected,
    Unconfirmed,
}

#[cfg(feature = "ui-production")]
pub async fn send_reserved_priority(
    agent: &str,
    payload: &str,
    attachments: &[String],
    callback: Option<&str>,
    reservation: &str,
) -> ReservedResult {
    let mut body = priority_body(payload, attachments, callback);
    body["reservation_id"] = serde_json::json!(reservation);
    let Ok(request) = post(&format!("{BASE_URL}/agents/{agent}/priority")).json(&body) else {
        return ReservedResult::Rejected;
    };
    let Ok(response) = request.send().await else {
        return ReservedResult::Unconfirmed;
    };
    match response.status() {
        201 => response
            .json()
            .await
            .map_or(ReservedResult::Unconfirmed, |receipt| {
                ReservedResult::Accepted(Box::new(receipt))
            }),
        // HTTP timeout and gateway/server failures cannot prove non-delivery.
        status if (400..500).contains(&status) && status != 408 => ReservedResult::Rejected,
        _ => ReservedResult::Unconfirmed,
    }
}

fn priority_body(
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> serde_json::Value {
    let mut body = serde_json::json!({ "payload": payload });
    if !attachments.is_empty() {
        body["attachments"] = serde_json::json!(attachments);
    }
    if let Some(cid) = callback_id {
        body["callback_id"] = serde_json::json!(cid);
    }
    body
}

async fn post_priority_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> Result<gloo_net::http::Response, String> {
    let body = priority_body(payload, attachments, callback_id);
    api_send(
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
