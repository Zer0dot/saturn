use serde::Deserialize;

use saturn_app_client::surfaces::conversation::ToolApprovalChoice;

use super::{api_call, api_call_unit, get, post, BASE_URL};
use crate::models::{AskedQuestion, AskedQuestionStatus, Asker, PendingQuestion};

/// Typed asker on a `Callback` row. `id` is omitted when `kind == "system"`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskerRef {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// Pending callbacks from `GET /callbacks/pending`; only fields the UI uses.
#[derive(Debug, Clone, PartialEq, Deserialize)]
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
    /// Batched ask (2+ questions as one unit); lets it restore intact after reload.
    #[serde(default)]
    pub sub_questions: Option<Vec<crate::models::SubQuestion>>,
    #[serde(default)]
    pub purpose: Option<String>,
}

impl PendingCallback {
    pub fn into_question(self, agent_title: String) -> Option<PendingQuestion> {
        let agent_id = self.asker.id.filter(|_| self.asker.kind == "agent")?;
        Some(PendingQuestion {
            agent_id,
            agent_title,
            callback_id: self.id,
            question: self.question.unwrap_or_default(),
            options: self.options.unwrap_or_default(),
            sub_questions: self.sub_questions.unwrap_or_default(),
            target_user: self.target_user_id,
            purpose: self.purpose,
            created_at: self.created_at as f64,
        })
    }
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

pub async fn decide_tool_approval(
    agent_id: &str,
    callback_id: &str,
    decision: ToolApprovalChoice,
) -> Result<(), String> {
    api_call_unit(
        post(&format!(
            "{BASE_URL}/agents/{agent_id}/tool-approvals/{callback_id}"
        )),
        Some(&serde_json::json!({ "decision": decision })),
        "decide_tool_approval",
        false,
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskAgentResponse {
    pub exchange_id: String,
    pub fork_id: String,
    pub callback_id: String,
}

/// Fork the target agent into a one-turn ephemeral responder (`POST /agents/{id}/ask`).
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

/// Row from `GET /agents/{id}/asked-questions`; missing fields default (old rows).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskedQuestionRow {
    pub id: String,
    #[serde(default)]
    pub exchange_id: Option<String>,
    #[serde(default)]
    pub skill_name: Option<String>,
    pub asker: AskerRef,
    /// The answering ephemeral fork; persistent target is the route param.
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
        // SSE timestamps are millis; ×1000 keeps hydrated rows on the same scale.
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
            exchange_id: row.exchange_id,
            skill_name: row.skill_name,
            asker,
            fork_id: row.to_agent,
            question: row.question.unwrap_or_default(),
            options,
            asked_at: row.created_at as f64 * 1000.0,
            status,
        }
    }
}

/// Every question asked of an agent, newest first, paginated.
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

#[cfg(feature = "ui-production")]
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AskExchangeResponse {
    pub exchange_id: String,
    pub root_callback_id: String,
    pub target_id: String,
    pub latest_fork_id: String,
    pub promoted_agent_id: Option<String>,
    pub turns: Vec<AskedQuestionRow>,
}

#[cfg(feature = "ui-production")]
impl AskExchangeResponse {
    pub fn valid_for(&self, target: &str, exchange: &str) -> bool {
        let mut ids = std::collections::HashSet::new();
        self.target_id == target
            && self.exchange_id == exchange
            && self.root_callback_id == exchange
            && self
                .turns
                .first()
                .is_some_and(|t| t.id == self.root_callback_id)
            && self
                .turns
                .last()
                .is_some_and(|t| t.to_agent == self.latest_fork_id)
            && self.turns.iter().all(|t| {
                ids.insert(&t.id) && matches!(t.status.as_str(), "pending" | "fulfilled" | "failed")
            })
    }
}

#[cfg(feature = "ui-production")]
pub async fn fetch_ask_exchange(fork_id: &str) -> Result<AskExchangeResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{fork_id}/ask-exchange")),
        None,
        "fetch_ask_exchange",
        false,
    )
    .await
}

#[cfg(feature = "ui-production")]
pub async fn follow_up_ask(
    fork_id: &str,
    question: &str,
    request_id: &str,
) -> Result<AskAgentResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{fork_id}/follow_up")),
        Some(&serde_json::json!({"question": question, "request_id": request_id})),
        "follow_up_ask",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, id: Option<&str>, status: &str) -> AskedQuestionRow {
        AskedQuestionRow {
            skill_name: None,
            id: "cb1".to_string(),
            exchange_id: None,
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
    fn callback_wire_retains_explicit_skill_provenance_and_accepts_legacy_rows() {
        let mut wire = serde_json::json!({
            "id":"skill-callback", "asker":{"kind":"agent", "id":"atlas"},
            "to_agent":"fork", "created_at":1, "status":"pending",
            "question":"skill:review-build"
        });
        let legacy: AskedQuestionRow = serde_json::from_value(wire.clone()).unwrap();
        assert!(AskedQuestion::from(legacy).skill_name.is_none());
        wire["skill_name"] = "review-build".into();
        let current: AskedQuestionRow = serde_json::from_value(wire).unwrap();
        assert_eq!(
            AskedQuestion::from(current).skill_name.as_deref(),
            Some("review-build")
        );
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
