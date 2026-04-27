use serde::Deserialize;

use super::HistoryEntry;

/// Typed sender identity from AMS `message.sent` SSE events.
/// See `docs/api/models.md` → MessageSender.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageSender {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum SseEvent {
    #[serde(rename = "agent_spawned")]
    AgentSpawned {
        id: String,
        parent_id: Option<String>,
        title: String,
        role: Option<String>,
    },

    #[serde(rename = "agent_terminated")]
    AgentTerminated {
        id: String,
        #[allow(dead_code)]
        reason: String,
    },

    #[serde(rename = "agent_workstream_entered")]
    AgentWorkstreamEntered {
        id: String,
        workstream: String,
    },

    #[serde(rename = "agent_workstream_exited")]
    AgentWorkstreamExited {
        id: String,
        workstream: String,
    },

    #[serde(rename = "message_sent")]
    MessageSent {
        id: String,
        sender: MessageSender,
        to: String,
        msg_type: String,
        payload: String,
        created_at: i64,
        #[allow(dead_code)]
        workstream: Option<String>,
        #[serde(default)]
        attachments: Vec<String>,
    },

    #[serde(rename = "message_processed")]
    MessageProcessed {
        id: String,
        agent_id: String,
    },

    #[serde(rename = "callback_created")]
    CallbackCreated {
        id: String,
        from: String,
        to: String,
    },

    #[serde(rename = "callback_fulfilled")]
    CallbackFulfilled {
        id: String,
    },

    #[serde(rename = "callback_failed")]
    CallbackFailed {
        id: String,
        #[allow(dead_code)]
        reason: String,
    },

    #[serde(rename = "agent_history_updated")]
    AgentHistoryUpdated {
        agent_id: String,
        entry: HistoryEntry,
    },

    #[serde(rename = "agent_status_changed")]
    AgentStatusChanged {
        id: String,
        status: String,
    },

    #[serde(rename = "workstream_dissolved")]
    WorkstreamDissolved {
        workstream: String,
    },

    #[serde(rename = "agent_compaction_started")]
    AgentCompactionStarted {
        agent_id: String,
        #[allow(dead_code)]
        token_count: u64,
    },

    #[serde(rename = "agent_compaction_completed")]
    AgentCompactionCompleted {
        agent_id: String,
        #[allow(dead_code)]
        summary_len: u64,
    },

    #[serde(rename = "agent_stream_chunk")]
    AgentStreamChunk {
        agent_id: String,
        content: String,
    },

    #[serde(rename = "agent_stream_end")]
    AgentStreamEnd {
        agent_id: String,
    },

    #[serde(rename = "agent_interrupted")]
    AgentInterrupted {
        id: String,
    },

    #[serde(rename = "agent_ask_user")]
    AgentAskUser {
        agent_id: String,
        agent_title: String,
        callback_id: String,
        question: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        target_user: Option<String>,
    },

    #[serde(rename = "github_connected")]
    GithubConnected {
        github_login: String,
        by_user_id: String,
    },

    #[serde(rename = "github_disconnected")]
    GithubDisconnected {
        by_user_id: String,
    },

    #[serde(rename = "integration_created")]
    IntegrationCreated {
        id: String,
        agent_id: String,
        kind: String,
        #[serde(default)]
        by_user_id: Option<String>,
        #[serde(default)]
        by_agent_id: Option<String>,
    },

    #[serde(rename = "integration_updated")]
    IntegrationUpdated {
        id: String,
        agent_id: String,
        kind: String,
        #[serde(default)]
        fields_changed: Vec<String>,
    },

    #[serde(rename = "integration_deleted")]
    IntegrationDeleted {
        id: String,
        agent_id: String,
        kind: String,
    },

    #[serde(rename = "integration_test_failed")]
    IntegrationTestFailed {
        id: String,
        agent_id: String,
        kind: String,
        reason: String,
    },
}
