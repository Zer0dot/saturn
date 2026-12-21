use serde::Deserialize;
use serde_json::json;

use super::{delete, get, post};
#[cfg(feature = "ui-production")]
use super::{ApiError, Stage};
use crate::models::InboxMessage;

pub async fn fetch_inbox(agent_id: &str) -> Result<Vec<InboxMessage>, String> {
    get(format!("agents/{agent_id}/inbox?include_processed=true"))
        .json("fetch_inbox")
        .await
}

pub async fn send_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
) -> Result<(), String> {
    post(format!("agents/{agent_id}/inbox"))
        .body(message_body(payload, attachments, None))
        .unit("send_message")
        .await
}

pub async fn send_priority_message(
    agent_id: &str,
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> Result<(), String> {
    post(format!("agents/{agent_id}/priority"))
        .body(message_body(payload, attachments, callback_id))
        .unit("send_priority")
        .await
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
    let body = callback.map_or_else(|| json!({}), |id| json!({"callback_id": id}));
    let Reservation { message_id } = post(format!("agents/{agent}/priority/reservations"))
        .body(body)
        .json::<_, String>("reserve_priority")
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
    let mut body = message_body(payload, attachments, callback);
    body["reservation_id"] = json!(reservation);
    let sent = post(format!("agents/{agent}/priority"))
        .body(body)
        .accept(201..=201)
        .json::<_, ApiError>("send_priority")
        .await;
    match sent {
        Ok(receipt) => ReservedResult::Accepted(Box::new(receipt)),
        Err(e) => unsent(e.stage),
    }
}

#[cfg(feature = "ui-production")]
fn unsent(stage: Stage) -> ReservedResult {
    match stage {
        Stage::Build => ReservedResult::Rejected,
        // HTTP timeout and gateway/server failures cannot prove non-delivery.
        Stage::Status(status) if (400..500).contains(&status) && status != 408 => {
            ReservedResult::Rejected
        }
        _ => ReservedResult::Unconfirmed,
    }
}

fn message_body(
    payload: &str,
    attachments: &[String],
    callback_id: Option<&str>,
) -> serde_json::Value {
    let mut body = json!({ "payload": payload });
    if !attachments.is_empty() {
        body["attachments"] = json!(attachments);
    }
    if let Some(cid) = callback_id {
        body["callback_id"] = json!(cid);
    }
    body
}

pub async fn decline_credential(agent_id: &str, callback_id: &str) -> Result<(), String> {
    post(format!(
        "agents/{agent_id}/callbacks/{callback_id}/decline-credential"
    ))
    .unit("decline_credential")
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
    post(format!("agents/{agent_id}/inbox/clear"))
        .json("clear_inbox")
        .await
}

pub async fn delete_message(agent_id: &str, msg_id: &str) -> Result<(), String> {
    delete(format!("agents/{agent_id}/inbox/{msg_id}"))
        .unit("delete_message")
        .await
}

#[cfg(all(test, feature = "ui-production"))]
mod tests {
    use super::*;

    #[test]
    fn only_a_provably_refused_reserved_send_is_rejected() {
        for (stage, rejected) in [
            (Stage::Build, true),
            (Stage::Status(400), true),
            (Stage::Status(409), true),
            (Stage::Status(499), true),
            (Stage::Status(408), false),
            (Stage::Status(500), false),
            (Stage::Status(502), false),
            (Stage::Status(200), false),
            (Stage::Send, false),
            (Stage::Decode, false),
        ] {
            let outcome = unsent(stage);
            assert_eq!(matches!(outcome, ReservedResult::Rejected), rejected);
            assert_eq!(matches!(outcome, ReservedResult::Unconfirmed), !rejected);
        }
    }
}
