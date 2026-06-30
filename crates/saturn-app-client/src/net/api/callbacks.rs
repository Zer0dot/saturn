use serde::Deserialize;

use super::{api_call, get, post, BASE_URL};
use crate::models::{AskedQuestion, AskedQuestionStatus, Asker};

/// Typed asker on a `Callback` row. `id` is omitted when `kind == "system"`
/// per `docs/api/models.md` → Callback.
#[derive(Debug, Deserialize)]
pub struct AskerRef {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// Pending user-facing callbacks from `GET /callbacks/pending`. Shape matches
/// the `Callback` model — only the fields the visualizer consumes are listed
/// (serde ignores unknown fields by default).
#[derive(Debug, Deserialize)]
pub struct PendingCallback {
    pub id: String,
    pub asker: AskerRef,
    pub created_at: i64,
    #[serde(default)]
    pub target_user_id: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    /// Batched ask: 2+ questions answered as one unit. Absent/empty for a
    /// single-question ask. Lets the pending-callback prepopulate restore a
    /// batched ask intact after reload/reconnect.
    #[serde(default)]
    pub sub_questions: Option<Vec<crate::models::SubQuestion>>,
    #[serde(default)]
    pub purpose: Option<String>,
}

pub async fn fetch_pending_callbacks() -> Result<Vec<PendingCallback>, String> {
    api_call(
        get(&format!("{BASE_URL}/callbacks/pending")),
        None,
        "fetch_pending_callbacks",
        false,
    )
    .await
}

/// One of the current user's outbound ephemeral asks from `POST /agents/{id}/ask`.
/// Returned by `GET /callbacks/asked`. Pending entries have `response_payload = None`;
/// fulfilled entries carry the fork's reply inline.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct AskedCallback {
    pub id: String,
    /// The fork that's answering. Persistent target is reachable via the
    /// fork's `ephemeral_parent_id`.
    pub to_agent: String,
    pub created_at: i64,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub response_payload: Option<String>,
}

#[allow(dead_code)] // bootstrap surface for the asked-questions panel — pending follow-up
pub async fn fetch_asked_callbacks() -> Result<Vec<AskedCallback>, String> {
    api_call(
        get(&format!("{BASE_URL}/callbacks/asked")),
        None,
        "fetch_asked_callbacks",
        false,
    )
    .await
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct AskAgentResponse {
    pub fork_id: String,
    pub callback_id: String,
}

/// Fork the target agent into a one-turn ephemeral responder.
/// `POST /agents/{id}/ask` — see docs/api/http.md.
pub async fn ask_agent(
    target_id: &str,
    question: &str,
    options: &[String],
) -> Result<AskAgentResponse, String> {
    let mut body = serde_json::json!({ "question": question });
    if !options.is_empty() {
        body["options"] = serde_json::json!(options);
    }
    api_call(
        post(&format!("{BASE_URL}/agents/{target_id}/ask")),
        Some(&body),
        "ask_agent",
        false,
    )
    .await
}

/// One row from `GET /agents/{id}/asked-questions` — the `Callback` shape,
/// limited to the fields the Asked tab consumes (serde ignores the rest). All
/// nullable fields are `#[serde(default)]` so an older Saturn that predates
/// `resolved_at`/`fail_reason` still parses (resolution time then falls back to
/// `created_at`).
#[derive(Debug, Deserialize)]
pub struct AskedQuestionRow {
    pub id: String,
    pub asker: AskerRef,
    /// The answering ephemeral fork. The persistent target is the route param.
    pub to_agent: String,
    pub created_at: i64,
    pub status: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Option<Vec<String>>,
    #[serde(default)]
    pub response_payload: Option<String>,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    #[serde(default)]
    pub fail_reason: Option<String>,
}

impl From<AskedQuestionRow> for AskedQuestion {
    fn from(row: AskedQuestionRow) -> Self {
        let asker = match row.asker.kind.as_str() {
            "agent" => Asker::Agent(row.asker.id.unwrap_or_default()),
            "user" => Asker::User(row.asker.id.unwrap_or_default()),
            _ => Asker::System,
        };
        let options = row.options.unwrap_or_default();
        // SSE timestamps are `Date::now()` millis (net/sse.rs); server seconds
        // × 1000 keeps hydrated and live rows on the same scale. `resolved_at`
        // falls back to `created_at` when absent.
        let resolved_at_ms = row.resolved_at.unwrap_or(row.created_at) as f64 * 1000.0;
        let status = match row.status.as_str() {
            "fulfilled" => AskedQuestionStatus::Resolved {
                response: row.response_payload.unwrap_or_default(),
                options: options.clone(),
                at: resolved_at_ms,
            },
            "failed" => AskedQuestionStatus::Failed {
                reason: row.fail_reason.unwrap_or_else(|| "failed".to_string()),
                at: resolved_at_ms,
            },
            _ => AskedQuestionStatus::Pending,
        };
        AskedQuestion {
            callback_id: row.id,
            asker,
            fork_id: row.to_agent,
            question: row.question.unwrap_or_default(),
            options,
            asked_at: row.created_at as f64 * 1000.0,
            status,
        }
    }
}

/// Every question asked of an agent (all asker kinds), newest first, paginated.
/// Canvas-shared: `GET /agents/{id}/asked-questions?limit=&offset=`.
pub async fn fetch_asked_questions(
    agent_id: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<AskedQuestionRow>, String> {
    api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/asked-questions?limit={limit}&offset={offset}"
        )),
        None,
        "fetch_asked_questions",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, id: Option<&str>, status: &str) -> AskedQuestionRow {
        AskedQuestionRow {
            id: "cb1".to_string(),
            asker: AskerRef {
                kind: kind.to_string(),
                id: id.map(str::to_string),
            },
            to_agent: "fork1".to_string(),
            created_at: 1_700,
            status: status.to_string(),
            question: Some("q?".to_string()),
            options: Some(vec!["a".to_string()]),
            response_payload: Some("answer".to_string()),
            resolved_at: Some(1_900),
            fail_reason: Some("responder_terminated".to_string()),
        }
    }

    #[test]
    fn maps_asker_kinds_including_system() {
        assert!(matches!(
            AskedQuestion::from(row("agent", Some("a1"), "pending")).asker,
            Asker::Agent(a) if a == "a1"
        ));
        assert!(matches!(
            AskedQuestion::from(row("user", Some("u1"), "pending")).asker,
            Asker::User(u) if u == "u1"
        ));
        assert!(matches!(
            AskedQuestion::from(row("system", None, "pending")).asker,
            Asker::System
        ));
    }

    #[test]
    fn maps_status_and_scales_timestamps_to_millis() {
        let pending = AskedQuestion::from(row("user", Some("u"), "pending"));
        assert_eq!(pending.status, AskedQuestionStatus::Pending);
        assert_eq!(pending.callback_id, "cb1");
        assert_eq!(pending.fork_id, "fork1");
        assert_eq!(pending.asked_at, 1_700_000.0, "created_at seconds × 1000");

        let done = AskedQuestion::from(row("agent", Some("a"), "fulfilled"));
        match done.status {
            AskedQuestionStatus::Resolved { response, at, .. } => {
                assert_eq!(response, "answer");
                assert_eq!(at, 1_900_000.0, "resolved_at seconds × 1000");
            }
            _ => panic!("expected Resolved"),
        }

        let failed = AskedQuestion::from(row("agent", Some("a"), "failed"));
        assert!(matches!(
            failed.status,
            AskedQuestionStatus::Failed { reason, .. } if reason == "responder_terminated"
        ));
    }

    #[test]
    fn resolved_at_falls_back_to_created_at_when_absent() {
        let mut r = row("agent", Some("a"), "fulfilled");
        r.resolved_at = None;
        match AskedQuestion::from(r).status {
            AskedQuestionStatus::Resolved { at, .. } => assert_eq!(at, 1_700_000.0),
            _ => panic!("expected Resolved"),
        }
    }
}
