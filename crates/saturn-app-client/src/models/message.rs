use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Deserialize a `Vec<T>` that may be `null` or absent in JSON.
fn deserialize_null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Standard,
    CallbackRequest,
    CallbackResponse,
    CallbackFailed,
    WorkstreamInvite,
    System,
}

impl MessageType {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::CallbackRequest => "callback_req",
            Self::CallbackResponse => "callback_res",
            Self::CallbackFailed => "callback_fail",
            Self::WorkstreamInvite => "ws_invite",
            Self::System => "system",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "standard" => Self::Standard,
            "callback_request" => Self::CallbackRequest,
            "callback_response" => Self::CallbackResponse,
            "callback_failed" => Self::CallbackFailed,
            "workstream_invite" => Self::WorkstreamInvite,
            "system" => Self::System,
            // Pre-urgency runtimes typed urgent messages 'priority'.
            "priority" => Self::Standard,
            _ => Self::Standard,
        }
    }
}

/// Delivery class, orthogonal to `MessageType`. Priority = queue-jumping,
/// workstream-bypassing, interrupts the recipient mid-turn.
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    #[default]
    Normal,
    Priority,
}

impl Urgency {
    pub fn is_priority(&self) -> bool {
        matches!(self, Self::Priority)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InboxMessageSender {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InboxMessage {
    pub id: String,
    /// REST API returns `sender: { kind, id }`. SSE path sets `from_agent` directly.
    #[serde(default)]
    pub sender: Option<InboxMessageSender>,
    /// Set by SSE handler; None for REST-fetched messages (use `sender` instead).
    #[serde(default)]
    pub from_agent: Option<String>,
    pub msg_type: MessageType,
    #[serde(default)]
    pub urgency: Urgency,
    pub payload: String,
    pub processed: bool,
    pub created_at: i64,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub attachments: Vec<String>,
    pub callback_id: Option<String>,
}

impl InboxMessage {
    /// Resolve the sender ID from either `sender.id` (REST) or `from_agent` (SSE).
    pub fn sender_id(&self) -> Option<&str> {
        self.from_agent
            .as_deref()
            .or_else(|| self.sender.as_ref().and_then(|s| s.id.as_deref()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySourceType {
    Standard,
    CallbackResponse,
    #[serde(other)]
    Other,
}

/// Canonical persisted provenance; protocol role does not imply authorship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOrigin {
    User,
    Agent,
    Runtime,
    Schedule,
    Watcher,
    Webhook,
    Compaction,
    ToolRoundLimit,
    #[serde(other)]
    Unknown,
}

impl HistoryOrigin {
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
    pub fn activity_label(self) -> Option<&'static str> {
        match self {
            Self::User | Self::Agent => None,
            Self::Runtime | Self::Unknown => Some("Runtime update"),
            Self::Schedule => Some("Schedule"),
            Self::Watcher => Some("Watcher"),
            Self::Webhook => Some("Webhook"),
            Self::Compaction => Some("Context compacted"),
            Self::ToolRoundLimit => Some("Tool round limit"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HistoryEntry {
    #[serde(default)]
    pub origin: Option<HistoryOrigin>,
    /// Optional canonical source type; unknown/missing cannot authorize generic Edit.
    #[serde(default)]
    pub msg_type: Option<HistorySourceType>,
    /// Canonical inbox identity, absent on older runtimes and non-inbox rows.
    #[serde(default)]
    pub message_id: Option<String>,
    pub role: String,
    pub content: Value,
    #[serde(default)]
    pub integration_ids: Vec<String>,
    pub created_at: f64,
    /// Monotonic per-agent insertion order (SQLite rowid, AUTOINCREMENT); authoritative ordering/dedup key. Not dense (gaps are normal); values are never reused, even after deletes or backup/restore. Compaction *replaces* history — old rows vanish and the surviving tail is re-issued under new, higher seqs — so refetch on the invalidation bump rather than diffing seqs across it. Absent on older Saturn (fall back to full-equality dedup).
    #[serde(default)]
    pub seq: Option<i64>,
    /// "user", "system", or an agent UUID; optional on older Saturn versions.
    #[serde(default)]
    pub from: Option<String>,
}

impl HistoryEntry {
    pub fn tool_integration_ids(&self) -> &[String] {
        if self.role.eq_ignore_ascii_case("tool") {
            &self.integration_ids
        } else {
            &[]
        }
    }
}

#[cfg(test)]
mod history_origin_tests {
    use super::*;

    #[test]
    fn canonical_origin_is_optional_unknown_safe_and_independent_of_role() {
        for (origin, expected) in [
            ("tool_round_limit", Some(HistoryOrigin::ToolRoundLimit)),
            ("compaction", Some(HistoryOrigin::Compaction)),
            ("watcher", Some(HistoryOrigin::Watcher)),
            ("user", Some(HistoryOrigin::User)),
            ("future_runtime", Some(HistoryOrigin::Unknown)),
        ] {
            let row: HistoryEntry = serde_json::from_value(serde_json::json!({"role":"Assistant","content":"notice","created_at":1.0,"origin":origin})).unwrap();
            assert_eq!(row.origin, expected);
        }
        let row: HistoryEntry = serde_json::from_value(
            serde_json::json!({"role":"Assistant","content":"legacy","created_at":1.0}),
        )
        .unwrap();
        assert_eq!(row.origin, None);
    }
}
