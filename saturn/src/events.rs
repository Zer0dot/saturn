use crate::db::MessageSender;
use serde::Serialize;
use tokio::sync::broadcast;

/// Polymorphic creator identity for integrations. Mirrors `MessageSender`
/// but excludes `System` (system never creates integrations).
// Mirrors `MessageSender`'s tag+content shape — clients read `by.kind` and `by.id` fields.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum IntegrationActor {
    User(String),
    Agent(String),
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SystemEvent {
    AgentSpawned {
        /// Set on ephemeral forks — points to the persistent agent whose
        /// history was inherited. None on persistent spawns. The visualizer
        /// reads this to decide rendering (orbital satellite vs canvas
        /// citizen) without needing a follow-up `/graph` round-trip.
        ephemeral_parent_id: Option<String>,
        id: String,
        parent_id: Option<String>,
        title: String,
        role: Option<String>,
    },
    AgentTerminated {
        id: String,
        reason: String,
    },
    /// A previously-terminated persistent agent was brought back to `idle` via
    /// `POST /agents/{id}/restore`. Mirrors `AgentSpawned`'s display fields so
    /// the visualizer can re-add the node without a `/graph` round-trip. The
    /// restored agent keeps its id + history; only its workspace was lost on
    /// termination (it boots with a fresh one).
    AgentRestored {
        id: String,
        title: String,
        role: Option<String>,
    },
    AgentStatusChanged {
        id: String,
        status: String,
    },
    AgentWorkstreamEntered {
        id: String,
        workstream: String,
    },
    AgentWorkstreamExited {
        id: String,
        workstream: String,
    },
    MessageSent {
        id: String,
        /// Typed sender: Agent(id), User(id), or System. Serialized as `{"kind": "...", "id": "..."}`.
        sender: MessageSender,
        to: String,
        msg_type: String,
        payload: String,
        created_at: i64,
        workstream: Option<String>,
        attachments: Vec<String>,
    },
    MessageProcessed {
        id: String,
        agent_id: String,
    },
    MessageDeleted {
        id: String,
        agent_id: String,
        /// Open enum (snake_case). Today's values: `user_deleted` (single DELETE
        /// endpoint), `cleared` (bulk POST /inbox/clear). Future code paths
        /// (e.g. `schedule_deleted` / `watcher_deleted` cascade from
        /// integration deletion) extend the set; treat as a hint, not a fixed
        /// enum.
        reason: String,
    },
    CallbackCreated {
        id: String,
        from: String,
        to: String,
    },
    CallbackFulfilled {
        id: String,
        /// The responder's answer payload — same string the callback's
        /// `response_payload` column was set to. Mirrors the existing
        /// `UserCallbackFulfilled.response` field so visualizers can render
        /// agent-asker answers inline alongside user-asker answers using
        /// one handler.
        response: String,
        /// Options echoed from the original `ask_user` / `ask_agent` call,
        /// when applicable. Empty for free-form callbacks.
        options: Vec<String>,
    },
    CallbackFailed {
        id: String,
        reason: String,
    },
    AgentHistoryUpdated {
        agent_id: String,
        entry: serde_json::Value,
    },
    CompactionStarted {
        agent_id: String,
        token_count: usize,
    },
    CompactionCompleted {
        agent_id: String,
        summary_len: usize,
    },
    /// Skill mutation events. `agent_id` is `None` when an operator drives the
    /// mutation via the REST surface; `Some(id)` when an agent uses the
    /// `create_skill`/`update_skill`/`delete_skill` tools.
    SkillCreated {
        agent_id: Option<String>,
        skill_name: String,
    },
    SkillUpdated {
        agent_id: Option<String>,
        skill_name: String,
    },
    SkillDeleted {
        agent_id: Option<String>,
        skill_name: String,
    },
    /// A skill was invoked via the `use_skill` tool. `fork_id` is set in
    /// ephemeral mode (the skill-execution fork's id) and None in persistent
    /// mode (the body was injected into the caller's own turn).
    SkillInvoked {
        caller_id: String,
        skill_name: String,
        ephemeral: bool,
        fork_id: Option<String>,
    },
    /// A skill scout was dispatched for `agent_id` (a persistent agent). Marks
    /// scout activity for observability; correlate with `SkillCreated` whose
    /// `agent_id` is this same parent to read the scout's hit rate.
    SkillScoutRan {
        agent_id: String,
    },
    WorkstreamDissolved {
        workstream: String,
    },
    AgentInterrupted {
        id: String,
        cause: String,
    },
    AgentErrored {
        id: String,
        error_message: String,
    },
    AgentStopped {
        id: String,
        was_executing: bool,
    },
    AgentsStoppedAll {
        stopped: usize,
    },
    AgentsInboxesCleared {
        agents_cleared: usize,
        messages_deleted_total: u64,
        outbound_callbacks_failed: usize,
        awaiting_user_callbacks_failed: usize,
        inbound_callbacks_failed: u64,
        auto_terminated_forks: u64,
    },
    DispatcherPaused {
        paused_since: i64,
    },
    DispatcherResumed {},
    AgentStreamChunk {
        agent_id: String,
        content: String,
    },
    /// Reasoning/thinking delta during streaming. Separate channel from
    /// `AgentStreamChunk` so the UI can render live thinking distinctly from
    /// the answer. Finalized reasoning still lands in history as a
    /// `ReasoningContent` part on `agent.history_updated`.
    AgentReasoningChunk {
        agent_id: String,
        content: String,
    },
    AgentStreamEnd {
        agent_id: String,
    },
    AgentAskUser {
        agent_id: String,
        agent_title: String,
        callback_id: String,
        /// The single question for a one-question ask. Empty string when the ask
        /// is a batch (2+ questions) — read `sub_questions` instead.
        question: String,
        /// Options for the single-question case. Empty for free-form or for a
        /// batch (per-question options live on each `sub_questions` entry).
        options: Vec<String>,
        /// Batched ask: 2+ questions answered as ONE unit. Empty for a
        /// single-question ask (use `question`/`options`). Each entry carries
        /// its own `question` + per-question `options`. The user answers the
        /// whole batch at once and the agent receives ONE combined response.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_questions: Vec<crate::db::SubQuestion>,
        /// If set, only this user_id can answer. None = any user (broadcast).
        target_user: Option<String>,
        /// Server-side intent that drives special handling on fulfillment.
        /// `Some("integration_credential" | "mcp_credential" | "watcher_credential")`
        /// signals a credential-collection ask — visualizers should render
        /// with masked input + lock affordance and avoid mirroring the
        /// answer in plaintext UI surfaces. `None` for plain `ask_user`.
        /// Wire shape is a free-form string (not the server-internal
        /// `CredentialPurpose` enum) so future credential kinds appear as
        /// new string values without a wire-protocol bump; the visualizer
        /// contract is "treat any non-null value ending in `_credential`
        /// as credential, fall back to plain text otherwise."
        purpose: Option<String>,
    },
    /// An agent asked another agent a question by creating an ephemeral
    /// fork. The visualizer renders the fork as an orbital satellite of the
    /// target plus a transient "asked" edge from asker to target. Fades on
    /// the matching `CallbackFulfilled` / `CallbackFailed` +
    /// `AgentTerminated` events.
    AgentAskAgent {
        asker_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        options: Vec<String>,
    },
    /// User-as-asker mirror of `AgentAskAgent`. Emitted when a user fires
    /// `POST /agents/:id/ask`. The visualizer renders the same orbital
    /// satellite but the asker-side of the "asked" edge originates at the
    /// user node rather than an agent. `user_id` lets clients filter for
    /// their own asks (forward-compatible with per-user SSE gating).
    UserAskAgent {
        user_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        options: Vec<String>,
    },
    /// Schedule-fire-as-fork mirror of `AgentAskAgent` and `UserAskAgent`.
    /// Emitted when an ephemeral schedule fires and spawns a fork against
    /// the persistent target. The visualizer renders the same orbital
    /// satellite and groups the eventual `CallbackFulfilled` response on
    /// the target's "asked" tab — alongside agent-asker + user-asker
    /// answers — so all forked work against the target appears in one
    /// place regardless of who fired it.
    ScheduleFireForked {
        schedule_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        message: String,
    },
    /// User-as-asker mirror of `CallbackFulfilled` — carries the response
    /// payload inline so the asking user's UI can render the answer without
    /// a follow-up fetch. Also persisted on the callback's `response_payload`
    /// column for users reconnecting after the event fired.
    UserCallbackFulfilled {
        callback_id: String,
        user_id: String,
        response: String,
        options: Vec<String>,
    },
    /// User-as-asker mirror of `CallbackFailed`. Fires when the fork (or any
    /// agent in the fork's cascade chain) terminates without answering, or
    /// when the user's inbox-message-deletion path rejects the callback.
    UserCallbackFailed {
        callback_id: String,
        user_id: String,
        reason: String,
    },
    GithubConnected {
        github_login: String,
        by_user_id: String,
    },
    GithubDisconnected {
        by_user_id: String,
    },
    /// The instance self-provisioned its GitHub App via the manifest flow. Lets
    /// other sessions refresh the connect panel out of the NOT_PROVISIONED state.
    GithubAppProvisioned {
        owner_login: Option<String>,
        by_user_id: String,
    },
    /// The instance forgot its self-provisioned GitHub App (full reset). Lets
    /// other sessions refresh the connect panel back to NOT_PROVISIONED.
    GithubAppDeprovisioned {
        by_user_id: String,
    },
    /// New integration created via `/agents/{id}/integrations`. The `by`
    /// field carries typed creator provenance (User or Agent).
    IntegrationCreated {
        id: String,
        agent_id: String,
        kind: String,
        by: IntegrationActor,
    },
    IntegrationUpdated {
        id: String,
        agent_id: String,
        kind: String,
        fields_changed: Vec<String>,
        by: IntegrationActor,
    },
    IntegrationDeleted {
        id: String,
        agent_id: String,
        kind: String,
        by: IntegrationActor,
    },
    /// One agent was unhooked from an integration that still exists for
    /// other agents. Distinct from `IntegrationDeleted` (row gone) — emitted
    /// by `delete_schedule` when other agents stay attached, and (future)
    /// by the detach REST endpoint.
    IntegrationDetached {
        id: String,
        agent_id: String,
        kind: String,
        by: IntegrationActor,
    },
    /// A trigger (schedule / webhook / watcher) caused a message to be
    /// enqueued for the associated agent. Emitted by the scheduler, the
    /// webhook receiver, and the watcher runtime.
    TriggerFired {
        integration_id: String,
        agent_id: String,
        kind: String,
        at: i64,
        message_preview: String,
    },
    IntegrationTestFailed {
        id: String,
        agent_id: String,
        kind: String,
        reason: String,
    },
    /// A BYOK provider API key was set or removed via the
    /// `/api/v1/provider-keys` API. The wire shape carries the provider
    /// name and the user who made the change; the value is NEVER part of
    /// the payload (the API surface never echoes it back either).
    /// Visualizer listens to refresh the settings panel inline without
    /// re-polling `GET /api/v1/provider-keys`.
    ProviderKeyUpdated {
        /// Canonical provider name — `anthropic` / `openai` / etc. Matches
        /// the `provider` field accepted by `POST /api/v1/provider-keys`.
        provider: String,
        /// `"set"` (POST upsert) or `"removed"` (DELETE).
        kind: String,
        /// User id of the operator who initiated the change. Lets the UI
        /// show "set by Alice 2m ago" in multi-user canvases without a
        /// follow-up `/users` round-trip.
        set_by_user_id: String,
    },
    /// The dispatchable model set (as returned by `GET /api/v1/models`)
    /// may have changed. Fires alongside `ProviderKeyUpdated` on every
    /// BYOK key set/remove — `provider` names the slot that mutated.
    /// Visualizer signal: re-fetch `GET /models` (or update client-side
    /// entries whose `provider` matches).
    ///
    /// **Emit-site discipline:** any future code path that mutates the
    /// dispatchable set (e.g. runtime model registration) MUST also emit
    /// this event. Today the only mutator is `/api/v1/provider-keys`.
    ModelsUpdated {
        /// BYOK provider slot whose mutation triggered the event. Matches
        /// the `provider` field on the paired `ProviderKeyUpdated`.
        provider: String,
    },
    /// A per-tier model alias was set (POST) or reverted to default (DELETE)
    /// via `/api/v1/settings/tier-models`. Per-tier delta shape (mirrors
    /// `provider_key.updated`); `model = None` signals a revert-to-default.
    SettingsTierModelsUpdated {
        /// `"cheap"` / `"normal"` / `"powerful"`.
        tier: String,
        /// Alias string as POSTed, or `None` when the override was DELETEd
        /// and the tier reverted to the `saturn.toml` / compile-time default.
        model: Option<String>,
        set_by_user_id: String,
    },
    /// The default-tier selector changed via `POST /api/v1/settings/models/default`.
    SettingsDefaultTierUpdated {
        /// `"cheap"` / `"normal"` / `"powerful"`.
        tier: String,
        set_by_user_id: String,
    },
    /// The global default reasoning effort changed via
    /// `POST /api/v1/settings/reasoning-effort`.
    SettingsReasoningEffortUpdated {
        /// `"off"` / `"low"` / `"medium"` / `"high"`.
        value: String,
        set_by_user_id: String,
    },
}

impl SystemEvent {
    /// SSE event name (e.g. "agent.spawned")
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::AgentSpawned { .. } => "agent.spawned",
            Self::AgentTerminated { .. } => "agent.terminated",
            Self::AgentRestored { .. } => "agent.restored",
            Self::AgentStatusChanged { .. } => "agent.status_changed",
            Self::AgentWorkstreamEntered { .. } => "agent.workstream_entered",
            Self::AgentWorkstreamExited { .. } => "agent.workstream_exited",
            Self::MessageSent { .. } => "message.sent",
            Self::MessageProcessed { .. } => "message.processed",
            Self::MessageDeleted { .. } => "message.deleted",
            Self::CallbackCreated { .. } => "callback.created",
            Self::CallbackFulfilled { .. } => "callback.fulfilled",
            Self::CallbackFailed { .. } => "callback.failed",
            Self::AgentHistoryUpdated { .. } => "agent.history_updated",
            Self::CompactionStarted { .. } => "agent.compaction_started",
            Self::CompactionCompleted { .. } => "agent.compaction_completed",
            Self::SkillCreated { .. } => "skill.created",
            Self::SkillUpdated { .. } => "skill.updated",
            Self::SkillDeleted { .. } => "skill.deleted",
            Self::SkillInvoked { .. } => "skill.invoked",
            Self::SkillScoutRan { .. } => "skill_scout.ran",
            Self::WorkstreamDissolved { .. } => "workstream.dissolved",
            Self::AgentInterrupted { .. } => "agent.interrupted",
            Self::AgentErrored { .. } => "agent.errored",
            Self::AgentStopped { .. } => "agent.stopped",
            Self::AgentsStoppedAll { .. } => "agents.stopped_all",
            Self::AgentsInboxesCleared { .. } => "agents.inboxes_cleared",
            Self::DispatcherPaused { .. } => "dispatcher.paused",
            Self::DispatcherResumed { .. } => "dispatcher.resumed",
            Self::AgentStreamChunk { .. } => "agent.stream_chunk",
            Self::AgentReasoningChunk { .. } => "agent.reasoning_chunk",
            Self::AgentStreamEnd { .. } => "agent.stream_end",
            Self::AgentAskUser { .. } => "agent.ask_user",
            Self::AgentAskAgent { .. } => "agent.ask_agent",
            Self::UserAskAgent { .. } => "user.ask_agent",
            Self::ScheduleFireForked { .. } => "schedule.fire_forked",
            Self::UserCallbackFulfilled { .. } => "user.callback_fulfilled",
            Self::UserCallbackFailed { .. } => "user.callback_failed",
            Self::GithubConnected { .. } => "github.connected",
            Self::GithubDisconnected { .. } => "github.disconnected",
            Self::GithubAppProvisioned { .. } => "github.app_provisioned",
            Self::GithubAppDeprovisioned { .. } => "github.app_deprovisioned",
            Self::IntegrationCreated { .. } => "integration.created",
            Self::IntegrationUpdated { .. } => "integration.updated",
            Self::IntegrationDeleted { .. } => "integration.deleted",
            Self::IntegrationDetached { .. } => "integration.detached",
            Self::TriggerFired { .. } => "trigger.fired",
            Self::IntegrationTestFailed { .. } => "integration.test_failed",
            Self::ProviderKeyUpdated { .. } => "provider_key.updated",
            Self::ModelsUpdated { .. } => "models.updated",
            Self::SettingsTierModelsUpdated { .. } => "settings.tier_models_updated",
            Self::SettingsDefaultTierUpdated { .. } => "settings.default_tier_updated",
            Self::SettingsReasoningEffortUpdated { .. } => "settings.reasoning_effort_updated",
        }
    }
}

/// Fire-and-forget emit. If no subscribers, the event is silently dropped —
/// but we log it so silent drops can be diagnosed. Set `RUST_LOG=saturn=debug`
/// (or narrower: `saturn::events=debug`) to trace every event over the wire.
pub fn emit(tx: &broadcast::Sender<SystemEvent>, event: SystemEvent) {
    let name = event.event_name();
    tracing::debug!(event = name, subscribers = tx.receiver_count(), "emit");
    if let Err(e) = tx.send(event) {
        tracing::warn!(event = name, error = %e, "SSE event dropped (no receivers)");
    }
}

/// Build the `[trigger:<kind>:<integration_id>]\n` line that prefixes
/// every inbound trigger message (schedule fires, watcher fires,
/// webhook receivers). The line is the NORMS reply-rule's detection
/// surface, so the format MUST stay consistent across all three
/// emission paths — that's why this helper exists.
pub fn build_trigger_prefix(kind: &str, integration_id: &str) -> String {
    format!("[trigger:{}:{}]\n", kind, integration_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn integration_actor_user_serializes_with_kind_and_id() {
        assert_eq!(
            serde_json::to_value(IntegrationActor::User("u1".into())).unwrap(),
            json!({"kind": "user", "id": "u1"})
        );
    }

    #[test]
    fn integration_actor_agent_serializes_with_kind_and_id() {
        assert_eq!(
            serde_json::to_value(IntegrationActor::Agent("a1".into())).unwrap(),
            json!({"kind": "agent", "id": "a1"})
        );
    }

    /// Build a sample `AgentAskUser` event with the given `purpose` and
    /// return the JSON payload. Used by the wire-shape tests below to
    /// avoid duplication.
    fn ask_user_payload(purpose: Option<String>) -> serde_json::Value {
        serde_json::to_value(SystemEvent::AgentAskUser {
            agent_id: "agt-1".into(),
            agent_title: "Test Agent".into(),
            callback_id: "cb-1".into(),
            question: "Provide a value".into(),
            options: vec![],
            sub_questions: vec![],
            target_user: None,
            purpose,
        })
        .unwrap()
    }

    /// Plain ask_user — `purpose` must serialize as JSON `null` (not absent).
    /// Visualizers branch on the presence of the key; consistent presence
    /// with REST `/callbacks/pending` keeps the wire contract identical
    /// across both surfaces.
    #[test]
    fn agent_ask_user_serializes_purpose_null_for_plain_question() {
        let payload = ask_user_payload(None);
        assert_eq!(payload["purpose"], serde_json::Value::Null);
        assert!(
            payload.as_object().unwrap().contains_key("purpose"),
            "purpose key must be present even when null"
        );
    }

    /// A single-question ask omits `sub_questions` from the wire (skip-empty),
    /// so existing clients see the unchanged shape.
    #[test]
    fn agent_ask_user_omits_sub_questions_when_empty() {
        let payload = ask_user_payload(None);
        assert!(
            !payload.as_object().unwrap().contains_key("sub_questions"),
            "single-question ask must not emit a sub_questions key"
        );
    }

    /// A batched ask serializes `sub_questions` as an array of {question,
    /// options} objects — the wire contract the visualizer renders as one form.
    #[test]
    fn agent_ask_user_serializes_sub_questions_for_batch() {
        let payload = serde_json::to_value(SystemEvent::AgentAskUser {
            agent_id: "agt-1".into(),
            agent_title: "Test Agent".into(),
            callback_id: "cb-1".into(),
            question: String::new(),
            options: vec![],
            sub_questions: vec![
                crate::db::SubQuestion {
                    question: "Color?".into(),
                    options: vec!["red".into(), "blue".into()],
                },
                crate::db::SubQuestion {
                    question: "Size?".into(),
                    options: vec![],
                },
            ],
            target_user: None,
            purpose: None,
        })
        .unwrap();
        let subs = payload["sub_questions"].as_array().unwrap();
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0]["question"], "Color?");
        assert_eq!(subs[0]["options"][1], "blue");
        assert_eq!(subs[1]["question"], "Size?");
        assert!(subs[1]["options"].as_array().unwrap().is_empty());
    }

    #[test]
    fn agent_ask_user_serializes_purpose_integration_credential() {
        let payload = ask_user_payload(Some(
            crate::db::CredentialPurpose::Integration
                .as_str()
                .to_string(),
        ));
        assert_eq!(payload["purpose"], "integration_credential");
    }

    #[test]
    fn agent_ask_user_serializes_purpose_mcp_credential() {
        let payload =
            ask_user_payload(Some(crate::db::CredentialPurpose::Mcp.as_str().to_string()));
        assert_eq!(payload["purpose"], "mcp_credential");
    }

    #[test]
    fn agent_ask_user_serializes_purpose_watcher_credential() {
        let payload = ask_user_payload(Some(
            crate::db::CredentialPurpose::Watcher.as_str().to_string(),
        ));
        assert_eq!(payload["purpose"], "watcher_credential");
    }

    /// Snapshot the full wire shape so a visualizer-contract drift (field
    /// rename, type bump on a sibling field, accidental skip_serializing)
    /// fails loudly.
    #[test]
    fn agent_ask_user_full_wire_shape_for_credential_ask() {
        let payload = ask_user_payload(Some("integration_credential".to_string()));
        assert_eq!(
            payload,
            json!({
                "type": "agent_ask_user",
                "agent_id": "agt-1",
                "agent_title": "Test Agent",
                "callback_id": "cb-1",
                "question": "Provide a value",
                "options": [],
                "target_user": null,
                "purpose": "integration_credential"
            })
        );
    }
}
