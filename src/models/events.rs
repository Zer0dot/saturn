use serde::Deserialize;

use super::HistoryEntry;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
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
        from: String,
        to: String,
        msg_type: String,
        payload: String,
        created_at: i64,
        workstream: Option<String>,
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
        token_count: u64,
    },

    #[serde(rename = "agent_compaction_completed")]
    AgentCompactionCompleted {
        agent_id: String,
        summary_len: u64,
    },
}
