//! What OpenAI does about earlier reasoning it cannot use: it refuses the
//! request, or it answers without the reasoning and reports that.
use super::Report;
use crate::executor::llm_retry::unwrap_stream;
use crate::{db, reasoning};
use genai::chat::{ChatRequest, ContentPart};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use tracing::{debug, error, info};

/// The digests of what to stop replaying after `error` refused `chat` for it;
/// none after any other error. It names one item at most, not all it refuses.
pub(in crate::executor::streaming) fn refused_state(
    error: &genai::Error,
    chat: &ChatRequest,
) -> BTreeSet<String> {
    let body = match unwrap_stream(error) {
        genai::Error::HttpError { status, body, .. } if matches!(status.as_u16(), 400 | 404) => {
            serde_json::from_str::<Value>(body).unwrap_or_default()
        }
        _ => return BTreeSet::new(),
    };
    // A gateway's body need not be an object.
    let error = &body["error"];
    let message = error["message"].as_str().unwrap_or_default();
    let is_named = |part: &&ContentPart| {
        let id = part.as_custom().and_then(|custom| {
            let item = custom.openai_resp_item().unwrap_or(&custom.data);
            item["id"].as_str()
        });
        id.is_some_and(|id| message.contains(&format!("'{id}'")))
    };
    let mut parts = chat.messages.iter().flat_map(|row| row.content.parts());
    let is_unreadable = error["code"] == "invalid_encrypted_content";
    match parts.find(is_named) {
        Some(part) if reasoning::free_id(part).is_some() => reasoning::free_id_digests(chat),
        None if !is_unreadable => BTreeSet::new(),
        _ => reasoning::encrypted_digests(chat),
    }
}

/// Logs what an answer left out. The request succeeded, so later ones stay as
/// they are.
pub(in crate::executor::streaming) async fn log_removals(
    report: &Report,
    pool: &db::SqlitePool,
    agent_id: &str,
    epoch: i64,
) {
    const TEXT: &str = "OpenAI answered without earlier reasoning";
    let (entries, context) = report.take().unwrap_or_default();
    let context = context.as_str();
    let mut ids_by_reason = BTreeMap::<&str, Vec<String>>::new();
    for entry in entries.as_array().into_iter().flatten() {
        if entry["action"] == "removed" {
            let [reason, id] = ["reason", "id"].map(|key| entry[key].as_str().unwrap_or_default());
            ids_by_reason.entry(reason).or_default().push(id.into());
        }
    }
    for (reason, ids) in ids_by_reason {
        let removed = ids.len();
        if !is_news(agent_id, epoch, reason, removed) {
            continue;
        }
        // The prompt that older reasoning is bound to is gone.
        let is_outdated = reason == "prefix_mismatch"
            && db::is_older_than_epoch(pool, epoch, &ids)
                .await
                .unwrap_or(false);
        match (reason, is_outdated) {
            ("turn_boundary", _) => debug!(agent_id, epoch, reason, removed, context, "{TEXT}"),
            ("model_mismatch", _) | (_, true) => {
                info!(agent_id, epoch, reason, removed, context, "{TEXT}")
            }
            _ => error!(agent_id, epoch, reason, removed, context, "{TEXT}"),
        }
    }
}

/// Whether more items are gone for `reason` than when the agent's epoch last
/// had news.
fn is_news(agent_id: &str, epoch: i64, reason: &str, removed: usize) -> bool {
    static TOLD: Mutex<BTreeMap<(String, String), (i64, usize)>> = Mutex::new(BTreeMap::new());
    let mut told = TOLD.lock().unwrap();
    let last = told.entry((agent_id.into(), reason.into())).or_default();
    let is_news = (epoch, removed) > *last;
    if is_news {
        *last = (epoch, removed);
    }
    is_news
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::{ChatMessage, MessageContent};
    use serde_json::json;

    #[test]
    fn a_refusal_costs_what_it_may_be_about_and_nothing_else() {
        let header = |id: &str, reasoning: Value| {
            json!({"type":"openai_resp_item", "item":{"type":"message", "id":id},
                "reasoning":reasoning})
        };
        let mut free = header("msg_free", Value::Null);
        free.as_object_mut().unwrap().remove("reasoning");
        let thought = json!({"type":"reasoning", "id":"rs_1", "encrypted_content":"x"});
        let chat = |parts: &[&Value]| {
            let parts = parts.iter().map(|data| (*data).clone());
            let parts = parts.map(|data| ContentPart::from_custom(data, None));
            let content = MessageContent::from_parts(parts.collect::<Vec<_>>());
            ChatRequest::new(vec![ChatMessage::assistant(content)])
        };
        let bound = header("msg_bound", json!(1));
        let all = chat(&[&free, &thought, &bound]);
        let (ids, thoughts) = (
            reasoning::free_id_digests(&all),
            reasoning::encrypted_digests(&all),
        );
        assert_eq!((ids.len(), thoughts.len()), (1, 1));
        assert_ne!(ids, thoughts);

        let missing = |id: &str| json!({"message":format!("Item with id '{id}' not found.")});
        let encrypted = json!({"code":"invalid_encrypted_content"});
        let none = BTreeSet::new();
        let refused = |status: u16, body: &str| {
            let error = genai::Error::HttpError {
                status: reqwest013::StatusCode::from_u16(status).unwrap(),
                canonical_reason: String::new(),
                headers: Default::default(),
                body: body.into(),
            };
            refused_state(&error, &all)
        };
        for (status, error, expected) in [
            (400, encrypted.clone(), &thoughts),
            (500, encrypted, &none),
            (404, missing("rs_1"), &thoughts),
            (400, missing("msg_bound"), &thoughts),
            (400, missing("msg_free"), &ids),
            (500, missing("msg_free"), &none),
            (404, missing("rs_12"), &none),
            (
                404,
                json!({"message":"The model 'gpt-5.6' does not exist"}),
                &none,
            ),
            (400, json!({"code":"context_length_exceeded"}), &none),
        ] {
            let body = json!({ "error": error }).to_string();
            assert_eq!(&refused(status, &body), expected, "{status} {body}");
            for body in [format!("[{body}]"), json!(body).to_string()] {
                assert_eq!(refused(status, &body), none, "{status} {body}");
            }
        }
        for body in ["404", "true", "null", "", "<html>", r#"{"error":"text"}"#] {
            for status in [400, 404, 500] {
                assert_eq!(refused(status, body), none, "{status} {body}");
            }
        }
    }

    #[test]
    fn a_removal_is_told_once_until_there_are_more() {
        for (epoch, reason, removed, expected) in [
            (1, "model_mismatch", 1, true),
            (1, "model_mismatch", 1, false),
            (1, "model_mismatch", 2, true),
            (1, "turn_boundary", 1, true),
            (1, "model_mismatch", 1, false),
            (1, "model_mismatch", 2, false),
            (2, "model_mismatch", 1, true),
            (2, "model_mismatch", 1, false),
        ] {
            let is_told = is_news("told once", epoch, reason, removed);
            assert_eq!(is_told, expected, "{epoch} {reason} {removed}");
        }
        assert!(is_news("another", 1, "model_mismatch", 1));
    }
}
