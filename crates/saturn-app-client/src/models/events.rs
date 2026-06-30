use serde::Deserialize;

use super::HistoryEntry;

/// Typed sender identity from Saturn `message.sent` SSE events.
/// See `docs/api/models.md` → MessageSender.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageSender {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// One question within a batched `ask_user`. A single ask may carry N of these
/// on the `sub_questions` field; the user answers the whole batch at once and
/// the agent receives one combined response. Mirrors the runtime `SubQuestion`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SubQuestion {
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
}

/// Wire events from Saturn. Many variants carry hint fields the visualizer
/// doesn't act on yet (`fork_id`, `callback_id` on user-asker events, etc.);
/// `#[allow(dead_code)]` suppresses the rustc-dead-code chatter without
/// dropping the fields from the parsed wire shape.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum SseEvent {
    #[serde(rename = "agent_spawned")]
    AgentSpawned {
        id: String,
        parent_id: Option<String>,
        title: String,
        role: Option<String>,
        #[serde(default)]
        ephemeral_parent_id: Option<String>,
    },

    #[serde(rename = "agent_terminated")]
    AgentTerminated { id: String },

    #[serde(rename = "agent_restored")]
    AgentRestored {
        id: String,
        title: String,
        role: Option<String>,
    },

    #[serde(rename = "agent_workstream_entered")]
    AgentWorkstreamEntered { id: String, workstream: String },

    #[serde(rename = "agent_workstream_exited")]
    AgentWorkstreamExited { id: String, workstream: String },

    #[serde(rename = "message_sent")]
    MessageSent {
        id: String,
        sender: MessageSender,
        to: String,
        msg_type: String,
        payload: String,
        created_at: i64,
        // Deserialized from SSE but unused — workstream tracked on the agent node instead.
        #[allow(dead_code)]
        workstream: Option<String>,
        #[serde(default)]
        attachments: Vec<String>,
    },

    #[serde(rename = "message_processed")]
    MessageProcessed { id: String, agent_id: String },

    /// Inbox row removed before processing — user click on the trash button,
    /// bulk `inbox/clear`, or future cascade reasons (`schedule_deleted` etc.).
    /// Treat `reason` as an open enum; visualizer currently only uses it for
    /// debug logging.
    #[serde(rename = "message_deleted")]
    MessageDeleted {
        id: String,
        agent_id: String,
        #[serde(default)]
        reason: String,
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
        #[serde(default)]
        response: String,
        #[serde(default)]
        options: Vec<String>,
    },

    #[serde(rename = "callback_failed")]
    CallbackFailed {
        id: String,
        #[serde(default)]
        reason: String,
    },

    #[serde(rename = "agent_history_updated")]
    AgentHistoryUpdated {
        agent_id: String,
        entry: HistoryEntry,
    },

    #[serde(rename = "agent_status_changed")]
    AgentStatusChanged { id: String, status: String },

    /// Fires alongside `agent.status_changed { status: "errored" }` when the
    /// dispatcher catches a genai error (rate limit / 5xx / auth / schema-
    /// reject). Carries the raw error text for an inline banner. Agent stays
    /// halted until `POST /agents/{id}/retry`.
    #[serde(rename = "agent_errored")]
    AgentErrored { id: String, error_message: String },

    #[serde(rename = "workstream_dissolved")]
    WorkstreamDissolved { workstream: String },

    // Saturn sends `"type": "compaction_started"` / `"compaction_completed"` —
    // the only events that don't carry the `agent_` prefix per docs/api/sse.md.
    // Easy to mistakenly normalize them here; don't.
    #[serde(rename = "compaction_started")]
    AgentCompactionStarted { agent_id: String },

    #[serde(rename = "compaction_completed")]
    AgentCompactionCompleted { agent_id: String },

    #[serde(rename = "agent_stream_chunk")]
    AgentStreamChunk { agent_id: String, content: String },

    #[serde(rename = "agent_reasoning_chunk")]
    AgentReasoningChunk { agent_id: String, content: String },

    #[serde(rename = "agent_stream_end")]
    AgentStreamEnd { agent_id: String },

    #[serde(rename = "agent_interrupted")]
    AgentInterrupted {
        id: String,
        // Saturn also sends `cause` (priority_message / operator_stop / terminated)
        // but the visualizer doesn't differentiate today — `interrupted` badge
        // looks identical regardless. Re-add typed field if/when UX wants
        // cause-specific copy.
    },

    /// Operator stopped the agent (POST /agents/{id}/stop or /stop-all).
    /// `was_executing` predicts whether an `agent.interrupted` event will
    /// follow. Status is NOT flipped by Saturn — the executor's post-turn cleanup
    /// handles Executing→Idle when the interrupted turn unwinds.
    #[serde(rename = "agent_stopped")]
    AgentStopped {
        id: String,
        #[serde(default)]
        was_executing: bool,
    },

    #[serde(rename = "agent_ask_user")]
    AgentAskUser {
        agent_id: String,
        agent_title: String,
        callback_id: String,
        question: String,
        #[serde(default)]
        options: Vec<String>,
        /// Batched ask: 2+ questions answered as one unit. Empty for a
        /// single-question ask (use `question`/`options`).
        #[serde(default)]
        sub_questions: Vec<SubQuestion>,
        #[serde(default)]
        target_user: Option<String>,
        #[serde(default)]
        purpose: Option<String>,
    },

    #[serde(rename = "agent_ask_agent")]
    AgentAskAgent {
        asker_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        #[serde(default)]
        options: Vec<String>,
    },

    #[serde(rename = "user_ask_agent")]
    UserAskAgent {
        user_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        #[serde(default)]
        options: Vec<String>,
    },

    #[serde(rename = "user_callback_fulfilled")]
    UserCallbackFulfilled {
        callback_id: String,
        user_id: String,
        response: String,
        #[serde(default)]
        options: Vec<String>,
    },

    #[serde(rename = "user_callback_failed")]
    UserCallbackFailed {
        callback_id: String,
        user_id: String,
        reason: String,
    },

    #[serde(rename = "github_connected")]
    GithubConnected {
        github_login: String,
        by_user_id: String,
    },

    #[serde(rename = "github_disconnected")]
    GithubDisconnected { by_user_id: String },

    #[serde(rename = "github_app_provisioned")]
    GithubAppProvisioned {
        owner_login: Option<String>,
        by_user_id: String,
    },

    #[serde(rename = "github_app_deprovisioned")]
    GithubAppDeprovisioned { by_user_id: String },

    #[serde(rename = "integration_created")]
    IntegrationCreated { agent_id: String },

    #[serde(rename = "integration_updated")]
    IntegrationUpdated { id: String, agent_id: String },

    #[serde(rename = "integration_deleted")]
    IntegrationDeleted { id: String, agent_id: String },

    #[serde(rename = "integration_test_failed")]
    IntegrationTestFailed { reason: String },

    /// A schedule, webhook, or watcher fired and queued a system message
    /// into the agent's inbox. Used to invalidate the integrations summary
    /// cache so the row body shows fresh `last_polled_at` / `last_fire_at`.
    #[serde(rename = "trigger_fired")]
    TriggerFired {
        agent_id: String,
        // integration_id, kind, at, message_preview also arrive but the
        // visualizer only needs agent_id to drive the invalidation. Add
        // explicit fields if v2 needs to render fire toasts.
    },

    /// Operator froze the dispatcher via `POST /dispatcher/pause`. Fires only
    /// on actual state flip — repeated pause calls don't re-emit. `paused_since`
    /// drives the live "paused 4m 12s" counter in the banner.
    #[serde(rename = "dispatcher_paused")]
    DispatcherPaused { paused_since: u64 },

    /// Operator unfroze the dispatcher via `POST /dispatcher/resume`. Fires
    /// only on actual state flip. Schedules that became due during the pause
    /// fire in a single sweep on the next tick (no double-fires).
    #[serde(rename = "dispatcher_resumed")]
    DispatcherResumed,

    /// A BYOK provider key was set or removed via `POST/DELETE /provider-keys`.
    /// The key value is never on the wire — visualizer only flips the relevant
    /// `ProviderKeysSummary` boolean inline.
    #[serde(rename = "provider_key_updated")]
    ProviderKeyUpdated {
        provider: String,
        kind: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// One tier alias changed via `POST/DELETE /settings/tier-models`. `model`
    /// is `Some` on POST (new alias), `None` on DELETE (revert to compile
    /// default — visualizer should re-fetch the GET shape to get the new
    /// effective value).
    #[serde(rename = "tier_models_updated")]
    TierModelsUpdated {
        tier: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Default tier selector changed via `POST /settings/models/default`.
    #[serde(rename = "default_tier_updated")]
    DefaultTierUpdated {
        tier: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Global default reasoning effort changed via `POST /settings/reasoning-effort`.
    #[serde(rename = "reasoning_effort_updated")]
    ReasoningEffortUpdated {
        #[serde(default)]
        value: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Server-side model registry's `dispatchable` set may have shifted —
    /// fires alongside `provider_key.updated` on every BYOK POST/DELETE.
    /// `provider` names the slot that mutated; visualizer refetches
    /// `GET /models` to pick up the new dispatchability bits.
    #[serde(rename = "models_updated")]
    ModelsUpdated {
        #[serde(default)]
        provider: String,
    },
}
