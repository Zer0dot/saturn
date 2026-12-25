use crate::db::{Agent, AgentStatus, Callback, MessageSender};
use serde::Serialize;

mod bus;
pub use bus::{Connection, EventBus, Frame, SubscribeError, MAX_SUBSCRIBED_AGENTS};

/// Actor for integration lifecycle events; the same wire shape as a sender.
pub type IntegrationActor = MessageSender;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SystemEvent {
    #[serde(skip)]
    ForViewer {
        viewer_id: String,
        event: Box<SystemEvent>,
    },
    AgentSpawned {
        /// The persistent agent this ephemeral fork was taken from; None otherwise.
        ephemeral_parent_id: Option<String>,
        id: String,
        parent_id: Option<String>,
        title: String,
        role: Option<String>,
        avatar_path: Option<String>,
    },
    AgentUpdated {
        id: String,
        title: String,
    },
    AgentTerminated {
        id: String,
        reason: String,
    },
    AgentRestored {
        id: String,
        title: String,
        role: Option<String>,
        avatar_path: Option<String>,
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
        sender: MessageSender,
        to: String,
        msg_type: String,
        urgency: String,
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
        /// Open set: `user_deleted` or `cleared` today.
        reason: String,
    },
    CallbackCreated {
        id: String,
        from: String,
        to: String,
    },
    CallbackFulfilled {
        id: String,
        response: String,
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
    /// History rows `seq >= from_seq` were deleted; clients refetch.
    HistoryReverted {
        agent_id: String,
        from_seq: i64,
        deleted: u64,
    },
    CompactionFailed {
        agent_id: String,
        reason: String,
    },
    /// `agent_id` is None for operator/REST-driven skill mutations.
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
    SkillInvoked {
        caller_id: String,
        skill_name: String,
        ephemeral: bool,
        fork_id: Option<String>,
    },
    SkillScoutRan {
        agent_id: String,
    },
    /// `attached_by`/`detached_by` is `scout`, `self` or `user`.
    SkillAttached {
        agent_id: String,
        skill_name: String,
        attached_by: String,
    },
    SkillDetached {
        agent_id: String,
        skill_name: String,
        detached_by: String,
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
    AgentProviderError {
        id: String,
        detail: String,
        retrying: bool,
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
    AgentReasoningChunk {
        agent_id: String,
        content: String,
    },
    AgentStreamEnd {
        agent_id: String,
    },
    /// Replaces the live text of `agent_id`. Built only by the bus.
    AgentStreamSnapshot {
        agent_id: String,
        content: String,
        reasoning: String,
    },
    /// Empties the connection's subscriptions. Built only by the bus.
    StreamReset {
        connection_id: String,
        /// `connected` or `lagged`.
        reason: String,
    },
    AgentAskUser {
        agent_id: String,
        agent_title: String,
        callback_id: String,
        /// Empty for a batch; each `sub_questions` entry carries its own.
        question: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_questions: Vec<crate::db::SubQuestion>,
        target_user: Option<String>,
        /// Only `_credential` purposes require masked input.
        purpose: Option<String>,
    },
    AgentAskAgent {
        asker_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exchange_id: Option<String>,
    },
    UserAskAgent {
        user_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        question: String,
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exchange_id: Option<String>,
    },
    ScheduleFireForked {
        schedule_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        message: String,
    },
    WatcherFireForked {
        watcher_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        message: String,
    },
    UserCallbackFulfilled {
        callback_id: String,
        user_id: String,
        response: String,
        options: Vec<String>,
    },
    UserCallbackFailed {
        callback_id: String,
        user_id: String,
        reason: String,
    },
    /// `by_user_id` is None when a reconcile observed a GitHub-side change.
    GithubConnected {
        github_login: String,
        by_user_id: Option<String>,
    },
    GithubDisconnected {
        by_user_id: Option<String>,
    },
    GithubAppProvisioned {
        owner_login: Option<String>,
        by_user_id: String,
    },
    GithubAppDeprovisioned {
        by_user_id: String,
    },
    GithubPatUpdated {
        login: String,
        by_user_id: String,
    },
    GithubPatCleared {
        by_user_id: String,
    },
    /// `mode` is `app` or `pat`.
    GithubAuthModeChanged {
        mode: String,
        by_user_id: String,
    },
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
    /// Carries the host only: approved addresses never reach subscribers.
    HostGrantGranted {
        agent_id: String,
        host: String,
    },
    HostGrantRevoked {
        agent_id: String,
        host: String,
    },
    /// The agent left an integration that still exists for others.
    IntegrationDetached {
        id: String,
        agent_id: String,
        kind: String,
        by: IntegrationActor,
    },
    /// `agent_id` is the spawned fork on an ephemeral fire.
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
    IntegrationAuthorizationRequired {
        id: String,
        agent_id: String,
        integration_name: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        inline: bool,
    },
    /// Never carries the key value.
    ProviderKeyUpdated {
        provider: String,
        /// `set` or `removed`.
        kind: String,
        set_by_user_id: String,
    },
    /// Every mutator of the dispatchable model set must emit this.
    ModelsUpdated {
        provider: String,
    },
    SettingsTierModelsUpdated {
        tier: String,
        /// None when the tier reverted to its default.
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// Display name of the provider a heal moved the tier to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_name: Option<String>,
        /// The heal moved the tier off the Codex sign-in, onto an API key.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        from_sign_in: bool,
        set_by_user_id: String,
    },
    /// The stored Codex credential latched `refresh_failed`.
    CodexAuthInvalidated {},
    SettingsDefaultTierUpdated {
        tier: String,
        set_by_user_id: String,
    },
    SettingsReasoningEffortUpdated {
        value: String,
        set_by_user_id: String,
    },
    /// Never carries the key value; `selected` is the effective provider.
    WebSearchUpdated {
        provider: String,
        /// `key_set`, `key_removed` or `provider_selected`.
        kind: String,
        selected: Option<String>,
        set_by_user_id: String,
    },
    /// `value` is the effective cap after the set or revert.
    SettingsDispatcherCapUpdated {
        value: usize,
        set_by_user_id: String,
    },
    /// `override` is `null` on removal.
    SettingsModelContextUpdated {
        model: String,
        #[serde(rename = "override")]
        override_config: Option<crate::config::ModelContextOverride>,
        set_by_user_id: String,
    },
    ToolBlocked {
        agent_id: String,
        tool: String,
        summary: String,
        reason: String,
        source: String,
        decision_id: String,
        created_at: i64,
    },
}

impl SystemEvent {
    pub fn agent_spawned(agent: &Agent) -> Self {
        Self::AgentSpawned {
            ephemeral_parent_id: agent.ephemeral_parent_id.clone(),
            id: agent.id.clone(),
            parent_id: agent.parent_id.clone(),
            title: agent.title.clone(),
            role: agent.role.clone(),
            avatar_path: agent.avatar_path.clone(),
        }
    }

    pub fn status_changed(id: impl Into<String>, status: AgentStatus) -> Self {
        Self::AgentStatusChanged {
            id: id.into(),
            status: status.as_str().to_string(),
        }
    }

    /// `from` is the asker (agent id, `user:<id>` or `system`); `to` is the
    /// responder, or `user` for a user-facing ask.
    pub fn callback_created(callback: &Callback) -> Self {
        Self::CallbackCreated {
            id: callback.id.clone(),
            from: match &callback.asker {
                MessageSender::Agent(id) => id.clone(),
                MessageSender::User(id) => format!("user:{id}"),
                MessageSender::System => "system".to_string(),
            },
            to: callback.to_agent.clone().unwrap_or_else(|| "user".into()),
        }
    }

    /// The prompt for a user-facing callback row, as `agent_id` asked it.
    pub fn ask_user(
        agent_id: impl Into<String>,
        agent_title: impl Into<String>,
        callback: &Callback,
    ) -> Self {
        Self::AgentAskUser {
            agent_id: agent_id.into(),
            agent_title: agent_title.into(),
            callback_id: callback.id.clone(),
            question: callback.question.clone().unwrap_or_default(),
            options: callback.options.clone().unwrap_or_default(),
            sub_questions: callback.sub_questions.clone().unwrap_or_default(),
            target_user: callback.target_user_id.clone(),
            purpose: callback.purpose.clone(),
        }
    }

    pub fn integration_updated(
        id: impl Into<String>,
        agent_id: impl Into<String>,
        kind: impl Into<String>,
        fields_changed: impl IntoIterator<Item = impl Into<String>>,
        by: IntegrationActor,
    ) -> Self {
        Self::IntegrationUpdated {
            id: id.into(),
            agent_id: agent_id.into(),
            kind: kind.into(),
            fields_changed: fields_changed.into_iter().map(Into::into).collect(),
            by,
        }
    }

    /// The agent whose subscribers alone receive this event; None for a global
    /// one. Exhaustive so a new variant forces the choice.
    fn detail_agent(&self) -> Option<&str> {
        match self {
            Self::AgentHistoryUpdated { agent_id, .. }
            | Self::AgentStreamChunk { agent_id, .. }
            | Self::AgentReasoningChunk { agent_id, .. }
            | Self::AgentStreamEnd { agent_id, .. } => Some(agent_id),
            Self::ForViewer { .. }
            | Self::AgentSpawned { .. }
            | Self::AgentUpdated { .. }
            | Self::AgentTerminated { .. }
            | Self::AgentRestored { .. }
            | Self::AgentStatusChanged { .. }
            | Self::AgentWorkstreamEntered { .. }
            | Self::AgentWorkstreamExited { .. }
            | Self::MessageSent { .. }
            | Self::MessageProcessed { .. }
            | Self::MessageDeleted { .. }
            | Self::CallbackCreated { .. }
            | Self::CallbackFulfilled { .. }
            | Self::CallbackFailed { .. }
            | Self::CompactionStarted { .. }
            | Self::CompactionCompleted { .. }
            | Self::HistoryReverted { .. }
            | Self::CompactionFailed { .. }
            | Self::SkillCreated { .. }
            | Self::SkillUpdated { .. }
            | Self::SkillDeleted { .. }
            | Self::SkillInvoked { .. }
            | Self::SkillScoutRan { .. }
            | Self::SkillAttached { .. }
            | Self::SkillDetached { .. }
            | Self::WorkstreamDissolved { .. }
            | Self::AgentInterrupted { .. }
            | Self::AgentErrored { .. }
            | Self::AgentProviderError { .. }
            | Self::AgentStopped { .. }
            | Self::AgentsStoppedAll { .. }
            | Self::AgentsInboxesCleared { .. }
            | Self::DispatcherPaused { .. }
            | Self::DispatcherResumed { .. }
            | Self::AgentStreamSnapshot { .. }
            | Self::StreamReset { .. }
            | Self::AgentAskUser { .. }
            | Self::AgentAskAgent { .. }
            | Self::UserAskAgent { .. }
            | Self::ScheduleFireForked { .. }
            | Self::WatcherFireForked { .. }
            | Self::UserCallbackFulfilled { .. }
            | Self::UserCallbackFailed { .. }
            | Self::GithubConnected { .. }
            | Self::GithubDisconnected { .. }
            | Self::GithubAppProvisioned { .. }
            | Self::GithubAppDeprovisioned { .. }
            | Self::GithubPatUpdated { .. }
            | Self::GithubPatCleared { .. }
            | Self::GithubAuthModeChanged { .. }
            | Self::IntegrationCreated { .. }
            | Self::IntegrationUpdated { .. }
            | Self::IntegrationDeleted { .. }
            | Self::IntegrationDetached { .. }
            | Self::HostGrantGranted { .. }
            | Self::HostGrantRevoked { .. }
            | Self::TriggerFired { .. }
            | Self::IntegrationTestFailed { .. }
            | Self::IntegrationAuthorizationRequired { .. }
            | Self::ProviderKeyUpdated { .. }
            | Self::ModelsUpdated { .. }
            | Self::SettingsTierModelsUpdated { .. }
            | Self::CodexAuthInvalidated { .. }
            | Self::SettingsDefaultTierUpdated { .. }
            | Self::SettingsReasoningEffortUpdated { .. }
            | Self::WebSearchUpdated { .. }
            | Self::SettingsDispatcherCapUpdated { .. }
            | Self::SettingsModelContextUpdated { .. }
            | Self::ToolBlocked { .. } => None,
        }
    }

    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ForViewer { event, .. } => event.event_name(),
            Self::AgentSpawned { .. } => "agent.spawned",
            Self::AgentUpdated { .. } => "agent.updated",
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
            Self::HistoryReverted { .. } => "agent.history_reverted",
            Self::CompactionFailed { .. } => "agent.compaction_failed",
            Self::SkillCreated { .. } => "skill.created",
            Self::SkillUpdated { .. } => "skill.updated",
            Self::SkillDeleted { .. } => "skill.deleted",
            Self::SkillInvoked { .. } => "skill.invoked",
            Self::SkillScoutRan { .. } => "skill_scout.ran",
            Self::SkillAttached { .. } => "skill.attached",
            Self::SkillDetached { .. } => "skill.detached",
            Self::WorkstreamDissolved { .. } => "workstream.dissolved",
            Self::AgentInterrupted { .. } => "agent.interrupted",
            Self::AgentErrored { .. } => "agent.errored",
            Self::AgentProviderError { .. } => "agent.provider_error",
            Self::AgentStopped { .. } => "agent.stopped",
            Self::AgentsStoppedAll { .. } => "agents.stopped_all",
            Self::AgentsInboxesCleared { .. } => "agents.inboxes_cleared",
            Self::DispatcherPaused { .. } => "dispatcher.paused",
            Self::DispatcherResumed { .. } => "dispatcher.resumed",
            Self::AgentStreamChunk { .. } => "agent.stream_chunk",
            Self::AgentReasoningChunk { .. } => "agent.reasoning_chunk",
            Self::AgentStreamEnd { .. } => "agent.stream_end",
            Self::AgentStreamSnapshot { .. } => "agent.stream_snapshot",
            Self::StreamReset { .. } => "stream.reset",
            Self::AgentAskUser { .. } => "agent.ask_user",
            Self::AgentAskAgent { .. } => "agent.ask_agent",
            Self::UserAskAgent { .. } => "user.ask_agent",
            Self::ScheduleFireForked { .. } => "schedule.fire_forked",
            Self::WatcherFireForked { .. } => "watcher.fire_forked",
            Self::UserCallbackFulfilled { .. } => "user.callback_fulfilled",
            Self::UserCallbackFailed { .. } => "user.callback_failed",
            Self::GithubConnected { .. } => "github.connected",
            Self::GithubDisconnected { .. } => "github.disconnected",
            Self::GithubAppProvisioned { .. } => "github.app_provisioned",
            Self::GithubAppDeprovisioned { .. } => "github.app_deprovisioned",
            Self::GithubPatUpdated { .. } => "github.pat_updated",
            Self::GithubPatCleared { .. } => "github.pat_cleared",
            Self::GithubAuthModeChanged { .. } => "github.auth_mode_changed",
            Self::IntegrationCreated { .. } => "integration.created",
            Self::IntegrationUpdated { .. } => "integration.updated",
            Self::IntegrationDeleted { .. } => "integration.deleted",
            Self::IntegrationDetached { .. } => "integration.detached",
            Self::HostGrantGranted { .. } => "host_grant.granted",
            Self::HostGrantRevoked { .. } => "host_grant.revoked",
            Self::TriggerFired { .. } => "trigger.fired",
            Self::IntegrationTestFailed { .. } => "integration.test_failed",
            Self::IntegrationAuthorizationRequired { .. } => "integration.authorization_required",
            Self::ProviderKeyUpdated { .. } => "provider_key.updated",
            Self::ModelsUpdated { .. } => "models.updated",
            Self::SettingsTierModelsUpdated { .. } => "settings.tier_models_updated",
            Self::CodexAuthInvalidated { .. } => "codex.auth_invalidated",
            Self::SettingsDefaultTierUpdated { .. } => "settings.default_tier_updated",
            Self::SettingsReasoningEffortUpdated { .. } => "settings.reasoning_effort_updated",
            Self::WebSearchUpdated { .. } => "web_search.updated",
            Self::SettingsDispatcherCapUpdated { .. } => "settings.dispatcher_cap_updated",
            Self::SettingsModelContextUpdated { .. } => "settings.model_context_updated",
            Self::ToolBlocked { .. } => "tool.blocked",
        }
    }
}

/// Fire-and-forget; global events reach everyone, detail events subscribers.
pub fn emit(bus: &EventBus, event: SystemEvent) {
    bus.emit(event);
}

/// Emits `MessageSent` for a created `Message` row, deriving every field from it.
pub fn emit_message_sent(bus: &EventBus, msg: &crate::db::Message) {
    emit_message_sent_with_payload(bus, msg, msg.payload.clone());
}

/// As `emit_message_sent`, projecting `payload` instead of the stored body.
pub fn emit_message_sent_with_payload(bus: &EventBus, msg: &crate::db::Message, payload: String) {
    emit(
        bus,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: msg.sender.clone(),
            to: msg.to_agent.clone(),
            msg_type: msg.msg_type.as_str().to_string(),
            urgency: msg.urgency.as_str().to_string(),
            payload,
            created_at: msg.created_at,
            workstream: msg.workstream.clone(),
            attachments: msg.attachments.clone().unwrap_or_default(),
        },
    );
}

/// An `AgentHistoryUpdated` entry stamped with the persisted row identity
/// (clients dedup on `seq`); None when it is not a JSON object.
pub fn history_entry_json(
    message: &genai::chat::ChatMessage,
    from_label: &str,
    row: &crate::db::AppendedHistoryRow,
) -> Option<serde_json::Value> {
    let value = match serde_json::to_value(message) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "ChatMessage serialization failed; skipping agent.history_updated emit");
            return None;
        }
    };
    stamp_history_entry(value, from_label, row)
}

fn stamp_history_entry(
    mut entry: serde_json::Value,
    from_label: &str,
    row: &crate::db::AppendedHistoryRow,
) -> Option<serde_json::Value> {
    if !entry.is_object() {
        tracing::warn!(
            "history entry serialized to a non-object; skipping agent.history_updated emit"
        );
        return None;
    }
    crate::history_projection::stamp(&mut entry, Some(from_label), row);
    Some(entry)
}

/// `[trigger:<kind>:<integration_id>]\n`, parsed back by `HistoryOrigin`.
pub fn build_trigger_prefix(kind: &str, integration_id: &str) -> String {
    format!("[trigger:{}:{}]\n", kind, integration_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_and_provider_error_wire_shapes() {
        let context = crate::config::ModelContextOverride {
            max_tokens: Some(131_072),
            compact_threshold: None,
            retain_percent: Some(20),
            max_output_tokens: None,
        };
        for (event, name, expected) in [
            (
                SystemEvent::AgentProviderError {
                    id: "a1".into(),
                    detail: "503 UNAVAILABLE".into(),
                    retrying: true,
                },
                "agent.provider_error",
                json!({"type": "agent_provider_error", "id": "a1",
                    "detail": "503 UNAVAILABLE", "retrying": true}),
            ),
            (
                SystemEvent::SettingsDispatcherCapUpdated {
                    value: 12,
                    set_by_user_id: "user-xyz".into(),
                },
                "settings.dispatcher_cap_updated",
                json!({"type": "settings_dispatcher_cap_updated", "value": 12,
                    "set_by_user_id": "user-xyz"}),
            ),
            (
                SystemEvent::SettingsModelContextUpdated {
                    model: "openai::kimi-k2.6".into(),
                    override_config: Some(context),
                    set_by_user_id: "user-xyz".into(),
                },
                "settings.model_context_updated",
                json!({"type": "settings_model_context_updated", "model": "openai::kimi-k2.6",
                    "override": {"max_tokens": 131072, "retain_percent": 20},
                    "set_by_user_id": "user-xyz"}),
            ),
            (
                SystemEvent::SettingsModelContextUpdated {
                    model: "claude-sonnet-4-6".into(),
                    override_config: None,
                    set_by_user_id: "user-xyz".into(),
                },
                "settings.model_context_updated",
                json!({"type": "settings_model_context_updated", "model": "claude-sonnet-4-6",
                    "override": null, "set_by_user_id": "user-xyz"}),
            ),
        ] {
            assert_eq!(event.event_name(), name);
            assert_eq!(wire(event), expected);
        }
    }

    fn row(seq: i64, created_at: i64) -> crate::db::AppendedHistoryRow {
        crate::db::AppendedHistoryRow {
            seq,
            created_at,
            message_id: None,
            msg_type: None,
            origin: crate::history_projection::HistoryOrigin::Runtime,
            task_labels: Default::default(),
            integration_ids: Vec::new(),
        }
    }

    /// The entry must carry the persisted row's `seq`/`created_at` verbatim,
    /// else it diverges from a later REST fetch and breaks client dedup.
    #[test]
    fn history_entry_json_stamps_persisted_row_identity() {
        let msg = genai::chat::ChatMessage::user("hello");
        let entry = history_entry_json(&msg, "system", &row(42, 1_700_000_123)).unwrap();
        assert_eq!(entry.get("seq"), Some(&json!(42)));
        assert_eq!(entry.get("created_at"), Some(&json!(1_700_000_123)));
        assert_eq!(entry.get("from"), Some(&json!("system")));
        assert!(entry["content"].to_string().contains("hello"));
    }

    /// Clients silently drop a bare `null`/scalar entry, so none is emitted.
    #[test]
    fn stamp_history_entry_skips_non_object_instead_of_broadcasting_null() {
        let row = row(7, 1_700_000_000);
        assert!(stamp_history_entry(serde_json::Value::Null, "system", &row).is_none());
        assert!(stamp_history_entry(json!("scalar"), "system", &row).is_none());
        let stamped = stamp_history_entry(json!({"role": "user"}), "self", &row).unwrap();
        assert_eq!(stamped.get("seq"), Some(&json!(7)));
        assert_eq!(stamped.get("from"), Some(&json!("self")));
    }

    fn wire(event: SystemEvent) -> serde_json::Value {
        serde_json::to_value(event).unwrap()
    }

    fn callback(asker: serde_json::Value, extra: serde_json::Value) -> Callback {
        let mut row = json!({"id": "cb-1", "asker": asker, "status": "pending",
            "created_at": 0, "expected_wait_secs": 60, "kind": "ask"});
        row.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(row).unwrap()
    }

    #[test]
    fn agent_spawned_carries_the_row_identity() {
        let agent: Agent = serde_json::from_value(json!({"id": "f-1", "title": "Fork",
            "status": "idle", "last_activity": 0, "created_at": 0, "role": "r",
            "auto_terminate_after_callback": false, "is_skill_scout": false,
            "parent_id": "p-1", "ephemeral_parent_id": "t-1", "avatar_path": "a.png"}))
        .unwrap();
        assert_eq!(
            wire(SystemEvent::agent_spawned(&agent)),
            json!({"type": "agent_spawned", "ephemeral_parent_id": "t-1", "id": "f-1",
                "parent_id": "p-1", "title": "Fork", "role": "r", "avatar_path": "a.png"})
        );
    }

    #[test]
    fn status_changed_uses_the_status_wire_string() {
        for (status, text) in [
            (AgentStatus::Idle, "idle"),
            (AgentStatus::Executing, "executing"),
            (AgentStatus::Reconnecting, "reconnecting"),
            (AgentStatus::Errored, "errored"),
            (AgentStatus::Terminated, "terminated"),
        ] {
            assert_eq!(
                wire(SystemEvent::status_changed("a-1", status)),
                json!({"type": "agent_status_changed", "id": "a-1", "status": text})
            );
        }
    }

    #[test]
    fn callback_created_labels_the_asker_and_responder() {
        for (asker, to_agent, from, to) in [
            (
                json!({"kind": "agent", "id": "a-1"}),
                json!(null),
                "a-1",
                "user",
            ),
            (
                json!({"kind": "user", "id": "u-1"}),
                json!("f-1"),
                "user:u-1",
                "f-1",
            ),
            (json!({"kind": "system"}), json!("f-2"), "system", "f-2"),
        ] {
            let row = callback(asker, json!({"to_agent": to_agent}));
            assert_eq!(
                wire(SystemEvent::callback_created(&row)),
                json!({"type": "callback_created", "id": "cb-1", "from": from, "to": to})
            );
        }
    }

    #[test]
    fn ask_user_projects_single_and_batched_rows() {
        let agent = json!({"kind": "agent", "id": "a-1"});
        let single = callback(
            agent.clone(),
            json!({"question": "Q?", "options": ["y", "n"], "target_user_id": "u-1",
                "purpose": "integration_credential"}),
        );
        assert_eq!(
            wire(SystemEvent::ask_user("a-1", "Agent", &single)),
            json!({"type": "agent_ask_user", "agent_id": "a-1", "agent_title": "Agent",
                "callback_id": "cb-1", "question": "Q?", "options": ["y", "n"],
                "target_user": "u-1", "purpose": "integration_credential"})
        );
        let subs = json!([{"question": "Color?", "options": ["red", "blue"]},
            {"question": "Size?", "options": []}]);
        let batch = callback(agent, json!({"sub_questions": subs}));
        assert_eq!(
            wire(SystemEvent::ask_user("a-1", "Agent", &batch)),
            json!({"type": "agent_ask_user", "agent_id": "a-1", "agent_title": "Agent",
                "callback_id": "cb-1", "question": "", "options": [],
                "sub_questions": subs, "target_user": null, "purpose": null})
        );
    }

    #[test]
    fn integration_updated_accepts_static_and_owned_field_lists() {
        let expected = json!({"type": "integration_updated", "id": "i-1", "agent_id": "a-1",
            "kind": "mcp", "fields_changed": ["status", "last_error"],
            "by": {"kind": "agent", "id": "a-1"}});
        let by = || IntegrationActor::Agent("a-1".into());
        let fields = ["status", "last_error"];
        let event = SystemEvent::integration_updated("i-1", "a-1", "mcp", fields, by());
        assert_eq!(wire(event), expected);
        let owned = vec!["status".to_string(), "last_error".to_string()];
        let event = SystemEvent::integration_updated("i-1", "a-1", "mcp", owned, by());
        assert_eq!(wire(event), expected);
    }

    #[test]
    fn integration_actor_serializes_as_kind_and_id() {
        for (actor, expected) in [
            (
                IntegrationActor::User("u1".into()),
                json!({"kind": "user", "id": "u1"}),
            ),
            (
                IntegrationActor::Agent("a1".into()),
                json!({"kind": "agent", "id": "a1"}),
            ),
            (IntegrationActor::System, json!({"kind": "system"})),
        ] {
            assert_eq!(serde_json::to_value(actor).unwrap(), expected);
        }
    }
}
