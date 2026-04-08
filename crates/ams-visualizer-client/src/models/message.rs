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
    UserPriority,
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
            Self::UserPriority => "priority",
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
            "user_priority" => Self::UserPriority,
            "workstream_invite" => Self::WorkstreamInvite,
            "system" => Self::System,
            _ => Self::Standard,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InboxMessage {
    pub id: String,
    pub from_agent: Option<String>,
    pub msg_type: MessageType,
    pub payload: String,
    pub processed: bool,
    pub created_at: i64,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub attachments: Vec<String>,
    pub callback_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HistoryEntry {
    pub role: String,
    pub content: Value,
    pub created_at: f64,
    /// "user", "system", or an agent UUID. Optional for backwards compat with
    /// older AMS versions that don't send this field.
    #[serde(default)]
    pub from: Option<String>,
}
