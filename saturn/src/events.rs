use crate::db::{Agent, AgentStatus, Callback, MessageSender};
use serde::Serialize;
use tokio::sync::broadcast;

/// Actor for integration lifecycle events. Runtime changes carry no user or
/// agent identity.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum IntegrationActor {
    User(String),
    Agent(String),
    System,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SystemEvent {
    #[serde(skip)]
    ForViewer {
        viewer_id: String,
        event: Box<SystemEvent>,
    },
    AgentSpawned {
        /// Persistent agent whose history was inherited; None on persistent spawns.
        /// Visualizer uses this to decide orbital-satellite vs canvas-citizen
        /// rendering without a follow-up `/graph` round-trip.
        ephemeral_parent_id: Option<String>,
        id: String,
        parent_id: Option<String>,
        title: String,
        role: Option<String>,
        /// Set when the spawn already carries an avatar (duplicate); rides
        /// along so clients need no `/graph` round-trip (mirrors AgentRestored).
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
    /// Terminated agent restored to `idle` via `POST /agents/{id}/restore`.
    /// Mirrors `AgentSpawned`'s fields so the visualizer re-adds the node
    /// without a `/graph` round-trip; id + history persist, workspace is fresh.
    AgentRestored {
        id: String,
        title: String,
        role: Option<String>,
        // Authoritative on restore: fresh clients re-add the node from this
        // event alone, so the avatar must ride along.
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
        /// Typed sender: Agent(id)/User(id)/System, serialized as `{"kind","id"}`.
        sender: MessageSender,
        to: String,
        msg_type: String,
        /// `"normal"` or `"priority"` — orthogonal to `msg_type`.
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
        /// Open string enum (snake_case): `user_deleted` (DELETE endpoint) or
        /// `cleared` (bulk clear) today; treat as a hint, not a fixed set.
        reason: String,
    },
    CallbackCreated {
        id: String,
        from: String,
        to: String,
    },
    CallbackFulfilled {
        id: String,
        /// Responder's answer, same as the callback's `response_payload` column.
        /// Mirrors `UserCallbackFulfilled.response` so one handler renders both
        /// agent-asker and user-asker answers.
        response: String,
        /// Options echoed from the original ask call; empty for free-form callbacks.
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
    /// History rows `seq >= from_seq` were deleted; clients drop cached
    /// history and refetch (same contract as `agent.compaction_completed`).
    HistoryReverted {
        agent_id: String,
        from_seq: i64,
        deleted: u64,
    },
    /// Compaction attempt failed; the agent keeps its uncompacted history.
    CompactionFailed {
        agent_id: String,
        reason: String,
    },
    /// Skill mutation events. `agent_id` is None for operator/REST-driven
    /// mutations, Some(id) when an agent used create/update/delete_skill.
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
    /// `use_skill` invocation. `fork_id` set in ephemeral mode (execution
    /// fork's id), None in persistent mode (body injected into caller's turn).
    SkillInvoked {
        caller_id: String,
        skill_name: String,
        ephemeral: bool,
        fork_id: Option<String>,
    },
    /// Skill scout dispatched for `agent_id`. Correlate with `SkillCreated`
    /// sharing the same `agent_id` to read the scout's hit rate.
    SkillScoutRan {
        agent_id: String,
    },
    /// A skill entered/left an agent's prompt-visibility set. `attached_by`
    /// is `scout`/`self`/`user`; detach carries who removed it the same way.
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
    /// Provider call failed. `retrying` distinguishes a transient failure the
    /// executor is re-issuing from one that ended the turn.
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
    /// Reasoning/thinking delta, separate from `AgentStreamChunk` so the UI
    /// renders it distinctly. Finalized reasoning lands in history as a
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
        /// Single question for a one-question ask; empty string for a batch
        /// (2+ questions — read `sub_questions` instead).
        question: String,
        /// Options for the single-question case; empty for free-form or batch
        /// (per-question options live on each `sub_questions` entry).
        options: Vec<String>,
        /// Batched ask (2+ questions answered as one unit); empty for a
        /// single-question ask (use `question`/`options` instead). Each entry
        /// has its own question+options; the agent gets one combined response.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_questions: Vec<crate::db::SubQuestion>,
        /// If set, only this user_id can answer. None = any user (broadcast).
        target_user: Option<String>,
        /// Callback intent, or None for a plain ask. Only `_credential` suffixes
        /// require masked input. `github_repo_grant` is an ordinary options ask.
        purpose: Option<String>,
    },
    /// Agent asked another agent via an ephemeral fork. Visualizer renders the
    /// fork as an orbital satellite plus a transient "asked" edge, fading on
    /// the matching `CallbackFulfilled`/`CallbackFailed` + `AgentTerminated`.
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
    /// User-as-asker mirror of `AgentAskAgent` (`POST /agents/:id/ask`); the
    /// "asked" edge originates at the user node. `user_id` lets clients filter
    /// their own asks (forward-compat with per-user SSE gating).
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
    /// Schedule-fire-as-fork mirror of `AgentAskAgent`/`UserAskAgent`; emitted
    /// when an ephemeral schedule spawns a fork against the target. Groups
    /// under the target's "asked" tab alongside agent/user-asker answers.
    ScheduleFireForked {
        schedule_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        message: String,
    },
    /// Watcher-fire mirror of `ScheduleFireForked`; emitted when an ephemeral
    /// watcher fire (`persistent: false`, default) forks the target.
    WatcherFireForked {
        watcher_id: String,
        target_id: String,
        fork_id: String,
        callback_id: String,
        message: String,
    },
    /// User-as-asker mirror of `CallbackFulfilled`; carries the response
    /// inline so the UI renders it without a follow-up fetch. Also persisted
    /// to `response_payload` for users reconnecting after the event fired.
    UserCallbackFulfilled {
        callback_id: String,
        user_id: String,
        response: String,
        options: Vec<String>,
    },
    /// User-as-asker mirror of `CallbackFailed`: fires when the fork (or its
    /// cascade chain) terminates unanswered, or inbox-deletion rejects it.
    UserCallbackFailed {
        callback_id: String,
        user_id: String,
        reason: String,
    },
    /// `by_user_id: None` = reconcile-initiated (GitHub-side change, no actor).
    GithubConnected {
        github_login: String,
        by_user_id: Option<String>,
    },
    GithubDisconnected {
        by_user_id: Option<String>,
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
    /// A GitHub personal access token was saved or replaced (PAT auth active).
    GithubPatUpdated {
        login: String,
        by_user_id: String,
    },
    /// The stored GitHub PAT was forgotten; auth falls back to the App.
    GithubPatCleared {
        by_user_id: String,
    },
    /// The active GitHub auth method flipped: `mode` is `"app"` | `"pat"`.
    GithubAuthModeChanged {
        mode: String,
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
    /// Private-host reach granted or revoked for one agent. `host` only — the
    /// approved addresses are an implementation detail of the guard, and the
    /// event fans out to every subscriber.
    HostGrantGranted {
        agent_id: String,
        host: String,
    },
    HostGrantRevoked {
        agent_id: String,
        host: String,
    },
    /// Agent unhooked from an integration that still exists for others;
    /// distinct from `IntegrationDeleted` (row gone). Emitted by
    /// `delete_schedule` when other agents stay attached.
    IntegrationDetached {
        id: String,
        agent_id: String,
        kind: String,
        by: IntegrationActor,
    },
    /// A trigger (schedule/webhook/watcher) delivered a message — to the
    /// target's inbox on persistent fires, to a spawned fork on ephemeral
    /// ones (`agent_id` is then the fork). Emitted by the scheduler, webhook
    /// receiver, and watcher runtime.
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
    /// A remote MCP server needs the user to click Authorize; carries no secrets.
    IntegrationAuthorizationRequired {
        id: String,
        agent_id: String,
        integration_name: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        inline: bool,
    },
    /// BYOK key set/removed via `/api/v1/provider-keys`. Wire carries provider
    /// and user only — the value is NEVER included (API never echoes it back).
    /// Visualizer refreshes the settings panel inline without re-polling.
    ProviderKeyUpdated {
        /// Canonical provider name, matching `POST /api/v1/provider-keys`.
        provider: String,
        /// `"set"` (POST upsert) or `"removed"` (DELETE).
        kind: String,
        /// Operator user id; lets the UI show "set by Alice 2m ago" without a
        /// follow-up `/users` round-trip.
        set_by_user_id: String,
    },
    /// Dispatchable model set (`GET /api/v1/models`) may have changed;
    /// `provider` names the mutated slot. Every mutator of that set must
    /// emit this event.
    ModelsUpdated {
        /// BYOK provider slot mutated; matches paired `ProviderKeyUpdated.provider`.
        provider: String,
    },
    /// Per-tier model alias set (POST) or reverted (DELETE) via
    /// `/api/v1/settings/tier-models`; `model = None` means revert-to-default.
    SettingsTierModelsUpdated {
        /// `"cheap"` / `"normal"` / `"powerful"`.
        tier: String,
        /// Alias as POSTed, or None when DELETEd (reverts to saturn.toml default).
        model: Option<String>,
        /// Tier's resulting effort; absent when not adjustable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        set_by_user_id: String,
    },
    /// The background Codex token refresh was authoritatively rejected
    /// (400/401) and the stored credential latched `refresh_failed`. Mounted
    /// Settings must close authenticated actions (Refresh models) instead of
    /// discovering the invalidation as a 409 on click.
    CodexAuthInvalidated {},
    /// The default-tier selector changed via `POST /api/v1/settings/models/default`.
    SettingsDefaultTierUpdated {
        /// `"cheap"` / `"normal"` / `"powerful"`.
        tier: String,
        set_by_user_id: String,
    },
    /// The global default reasoning effort changed via
    /// `POST /api/v1/settings/reasoning-effort`.
    SettingsReasoningEffortUpdated {
        /// `"off"` / `"low"` / `"medium"` / `"high"` / `"xhigh"` / `"max"`.
        value: String,
        set_by_user_id: String,
    },
    /// Web-search key set/removed or provider selected via `/api/v1/web-search`.
    /// Wire never carries the key value. `selected` is the post-mutation
    /// effective provider so clients update without a follow-up GET.
    WebSearchUpdated {
        /// The mutated/selected provider ("tavily"/"exa").
        provider: String,
        /// `"key_set"` / `"key_removed"` / `"provider_selected"`.
        kind: String,
        /// Effective provider after the mutation; `null` when no key remains.
        selected: Option<String>,
        set_by_user_id: String,
    },
    /// Dispatcher concurrency cap set (POST) or reverted to the config
    /// default (DELETE) via `/api/v1/settings/dispatcher-cap`; `value` is
    /// the post-mutation effective cap either way.
    SettingsDispatcherCapUpdated {
        value: usize,
        set_by_user_id: String,
    },
    /// Per-model context override set (POST) or removed (DELETE) via
    /// `/api/v1/settings/model-context`; `override` is `null` on removal.
    SettingsModelContextUpdated {
        /// Resolved genai model string (canonical override key).
        model: String,
        #[serde(rename = "override")]
        override_config: Option<crate::config::ModelContextOverride>,
        set_by_user_id: String,
    },
    /// Auto mode blocked a tool call; the agent got a tool error instead.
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

    pub(crate) fn for_viewer(self, viewer_id: &str) -> Option<Self> {
        match self {
            Self::ForViewer {
                viewer_id: target,
                event,
            } => (target == viewer_id).then_some(*event),
            event => Some(event),
        }
    }

    /// SSE event name (e.g. "agent.spawned")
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

/// Fire-and-forget emit; silently dropped if no subscribers (logged so drops
/// are diagnosable). `RUST_LOG=saturn::events=debug` traces every event.
pub fn emit(tx: &broadcast::Sender<SystemEvent>, event: SystemEvent) {
    let name = event.event_name();
    tracing::debug!(event = name, subscribers = tx.receiver_count(), "emit");
    if let Err(e) = tx.send(event) {
        tracing::warn!(event = name, error = %e, "SSE event dropped (no receivers)");
    }
}

/// Emits `MessageSent` for a created `Message` row, deriving every field from it.
pub fn emit_message_sent(tx: &broadcast::Sender<SystemEvent>, msg: &crate::db::Message) {
    emit_message_sent_with_payload(tx, msg, msg.payload.clone());
}

/// As `emit_message_sent`, projecting `payload` instead of the stored body.
pub fn emit_message_sent_with_payload(
    tx: &broadcast::Sender<SystemEvent>,
    msg: &crate::db::Message,
    payload: String,
) {
    emit(
        tx,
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

/// Serialize a ChatMessage as an `AgentHistoryUpdated` entry stamped with the
/// persisted row's `seq` + `created_at`, so the SSE payload matches a later
/// REST fetch (clients dedup on `seq`). `None` when it isn't a JSON object:
/// skip the emit, since clients silently drop a bare `null` entry.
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

/// Stamp identity/`from` onto a serialized entry; `None` if it isn't a JSON
/// object.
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

/// Builds the `[trigger:<kind>:<integration_id>]\n` prefix for every
/// inbound trigger message (schedule/watcher/webhook). Format MUST stay
/// consistent across all three — this helper is the single source.
pub fn build_trigger_prefix(kind: &str, integration_id: &str) -> String {
    format!("[trigger:{}:{}]\n", kind, integration_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Locks the provider-error wire shape; the client keys its toast on it.
    #[test]
    fn agent_provider_error_wire_shape() {
        let event = SystemEvent::AgentProviderError {
            id: "a1".to_string(),
            detail: "503 UNAVAILABLE".to_string(),
            retrying: true,
        };
        assert_eq!(event.event_name(), "agent.provider_error");
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "type": "agent_provider_error",
                "id": "a1",
                "detail": "503 UNAVAILABLE",
                "retrying": true
            })
        );
    }

    /// Locks the dispatcher-cap settings event wire shape.
    #[test]
    fn settings_dispatcher_cap_updated_wire_shape() {
        let event = SystemEvent::SettingsDispatcherCapUpdated {
            value: 12,
            set_by_user_id: "user-xyz".to_string(),
        };
        assert_eq!(event.event_name(), "settings.dispatcher_cap_updated");
        let payload = serde_json::to_value(&event).unwrap();
        assert_eq!(
            payload,
            json!({
                "type": "settings_dispatcher_cap_updated",
                "value": 12,
                "set_by_user_id": "user-xyz"
            })
        );
    }

    /// Locks the model-context settings event wire shape (SSE name + type
    /// tag + sparse `override` object) — the visualizer keys off both.
    #[test]
    fn settings_model_context_updated_wire_shape() {
        let event = SystemEvent::SettingsModelContextUpdated {
            model: "openai::kimi-k2.6".to_string(),
            override_config: Some(crate::config::ModelContextOverride {
                max_tokens: Some(131_072),
                compact_threshold: None,
                retain_percent: Some(20),
                max_output_tokens: None,
            }),
            set_by_user_id: "user-xyz".to_string(),
        };
        assert_eq!(event.event_name(), "settings.model_context_updated");
        let payload = serde_json::to_value(&event).unwrap();
        assert_eq!(
            payload,
            json!({
                "type": "settings_model_context_updated",
                "model": "openai::kimi-k2.6",
                "override": { "max_tokens": 131072, "retain_percent": 20 },
                "set_by_user_id": "user-xyz"
            })
        );

        let removed = SystemEvent::SettingsModelContextUpdated {
            model: "claude-sonnet-4-6".to_string(),
            override_config: None,
            set_by_user_id: "user-xyz".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&removed).unwrap()["override"],
            serde_json::Value::Null
        );
    }

    /// The entry must carry the persisted row's `seq`/`created_at` verbatim,
    /// else it diverges from a later REST fetch and breaks client dedup.
    #[test]
    fn history_entry_json_stamps_persisted_row_identity() {
        let msg = genai::chat::ChatMessage::user("hello");
        let row = crate::db::AppendedHistoryRow {
            seq: 42,
            created_at: 1_700_000_123,
            message_id: None,
            msg_type: None,
            origin: crate::history_projection::HistoryOrigin::Runtime,
            task_labels: Default::default(),
            integration_ids: Vec::new(),
        };
        let entry = history_entry_json(&msg, "system", &row).expect("object entry stamps");
        assert_eq!(entry.get("seq"), Some(&json!(42)));
        assert_eq!(entry.get("created_at"), Some(&json!(1_700_000_123)));
        assert_eq!(entry.get("from"), Some(&json!("system")));
        assert!(
            entry
                .get("content")
                .map(|c| c.to_string())
                .unwrap_or_default()
                .contains("hello"),
            "message content must survive serialization"
        );
    }

    /// A non-object serialization must yield `None` so the caller skips the
    /// emit; clients silently drop a bare `null`/scalar entry.
    #[test]
    fn stamp_history_entry_skips_non_object_instead_of_broadcasting_null() {
        let row = crate::db::AppendedHistoryRow {
            seq: 7,
            created_at: 1_700_000_000,
            message_id: None,
            msg_type: None,
            origin: crate::history_projection::HistoryOrigin::Runtime,
            task_labels: Default::default(),
            integration_ids: Vec::new(),
        };
        assert!(stamp_history_entry(serde_json::Value::Null, "system", &row).is_none());
        assert!(stamp_history_entry(json!("scalar"), "system", &row).is_none());
        let stamped =
            stamp_history_entry(json!({"role": "user"}), "self", &row).expect("an object stamps");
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
        let batch = callback(
            agent,
            json!({"sub_questions": [{"question": "Size?", "options": []}]}),
        );
        assert_eq!(
            wire(SystemEvent::ask_user("a-1", "Agent", &batch)),
            json!({"type": "agent_ask_user", "agent_id": "a-1", "agent_title": "Agent",
                "callback_id": "cb-1", "question": "", "options": [],
                "sub_questions": [{"question": "Size?", "options": []}],
                "target_user": null, "purpose": null})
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

    /// Builds a sample `AgentAskUser` payload for the wire-shape tests below.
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

    /// Purpose must serialize as JSON null (not absent) for plain ask_user —
    /// keeps the wire contract identical to REST `/callbacks/pending`.
    #[test]
    fn agent_ask_user_serializes_purpose_null_for_plain_question() {
        let payload = ask_user_payload(None);
        assert_eq!(payload["purpose"], serde_json::Value::Null);
        assert!(
            payload.as_object().unwrap().contains_key("purpose"),
            "purpose key must be present even when null"
        );
    }

    /// Single-question ask omits `sub_questions` from the wire for existing-client compat.
    #[test]
    fn agent_ask_user_omits_sub_questions_when_empty() {
        let payload = ask_user_payload(None);
        assert!(
            !payload.as_object().unwrap().contains_key("sub_questions"),
            "single-question ask must not emit a sub_questions key"
        );
    }

    /// Batched ask serializes `sub_questions` as {question,options}[], one form.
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

    /// Snapshots the full wire shape so contract drift (rename, type bump,
    /// accidental skip_serializing) fails loudly.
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
