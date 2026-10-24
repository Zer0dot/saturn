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
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HistoryEntry {
    /// Optional canonical source type; unknown/missing cannot authorize generic Edit.
    #[serde(default)]
    pub msg_type: Option<HistorySourceType>,
    /// Canonical inbox identity, absent on older runtimes and non-inbox rows.
    #[serde(default)]
    pub message_id: Option<String>,
    pub role: String,
    pub content: Value,
    pub created_at: f64,
    /// Monotonic per-agent insertion order (SQLite rowid, AUTOINCREMENT); authoritative ordering/dedup key. Not dense (gaps are normal); values are never reused, even after deletes or backup/restore. Compaction *replaces* history — old rows vanish and the surviving tail is re-issued under new, higher seqs — so refetch on the invalidation bump rather than diffing seqs across it. Absent on older Saturn (fall back to full-equality dedup).
    #[serde(default)]
    pub seq: Option<i64>,
    /// "user", "system", or an agent UUID; optional on older Saturn versions.
    #[serde(default)]
    pub from: Option<String>,
}
