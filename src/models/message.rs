use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Standard,
    CallbackRequest,
    CallbackResponse,
    CallbackFailed,
    UserPriority,
    WorkstreamInvite,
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
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HistoryEntry {
    pub role: String,
    pub content: Value,
    pub created_at: f64,
}
