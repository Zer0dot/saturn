use std::marker::PhantomData;

use serde::Deserialize;

use super::HistoryEntry;

/// Typed sender identity from Saturn `message.sent` SSE events.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageSender {
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
}

/// One question within a batched `ask_user`; the batch is answered as one
/// combined response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SubQuestion {
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
}

/// Monotonic sequencing for async sign-in status reads. Every read takes a new
/// ticket; only the newest ticket may write, so a request that read the old
/// healthy row just before `*.auth_invalidated` cannot land after the event
/// and reopen authenticated UI actions. The epoch counts invalidations.
pub struct StatusRequestRevision<S>(u64, u64, PhantomData<fn() -> S>);

impl<S> Clone for StatusRequestRevision<S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for StatusRequestRevision<S> {}
impl<S> Default for StatusRequestRevision<S> {
    fn default() -> Self {
        Self(0, 0, PhantomData)
    }
}
impl<S> PartialEq for StatusRequestRevision<S> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.1 == other.1
    }
}

impl<S> StatusRequestRevision<S> {
    pub fn begin(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        self.0
    }

    pub fn is_current(self, ticket: u64) -> bool {
        self.0 == ticket
    }

    pub fn invalidate(&mut self) {
        self.begin();
        self.1 = self.1.wrapping_add(1);
    }

    pub fn invalidation_epoch(self) -> u64 {
        self.1
    }
}

pub type CodexStatusRequestRevision = StatusRequestRevision<super::CodexStatus>;
pub type ClaudeStatusRequestRevision = StatusRequestRevision<super::ClaudeStatus>;

pub trait SignInStatus {
    fn mark_needs_relogin(&mut self);
    fn is_authenticated(&self) -> bool;
}

impl SignInStatus for super::CodexStatus {
    fn mark_needs_relogin(&mut self) {
        self.needs_relogin = true;
    }
    fn is_authenticated(&self) -> bool {
        self.connected && !self.needs_relogin
    }
}

impl SignInStatus for super::ClaudeStatus {
    fn mark_needs_relogin(&mut self) {
        self.needs_relogin = true;
    }
    fn is_authenticated(&self) -> bool {
        self.connected && !self.needs_relogin
    }
}

/// Fail closed on an authoritative `*.auth_invalidated`: a mounted view keeps
/// the account's plan/model readout, but every authenticated action closes at
/// once instead of surfacing the lapse as a 409. `None` stays `None`.
pub fn status_after_auth_invalidation<S: SignInStatus>(status: Option<S>) -> Option<S> {
    status.map(|mut s| {
        s.mark_needs_relogin();
        s
    })
}

/// Wire events from Saturn; some fields unused today but kept for wire shape.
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
        /// Non-null only when the spawn carries an avatar (duplicate).
        #[serde(default)]
        avatar_path: Option<String>,
    },

    #[serde(rename = "agent_terminated")]
    AgentTerminated {
        id: String,
        #[serde(default)]
        reason: Option<String>,
    },

    #[serde(rename = "agent_restored")]
    AgentRestored {
        id: String,
        title: String,
        role: Option<String>,
        #[serde(default)]
        avatar_path: Option<String>,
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
        #[serde(default)]
        urgency: crate::models::Urgency,
        payload: String,
        created_at: i64,
        // Unused: workstream is tracked on the agent node instead.
        #[allow(dead_code)]
        workstream: Option<String>,
        #[serde(default)]
        attachments: Vec<String>,
    },

    #[serde(rename = "message_processed")]
    MessageProcessed { id: String, agent_id: String },

    /// Inbox row removed before processing (trash/clear/cascade); `reason`
    /// is open, debug-only.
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

    /// Metadata-only invalidation; full configuration uses its authenticated API.
    #[serde(rename = "agent_updated")]
    AgentUpdated { id: String, title: String },

    #[serde(rename = "agent_status_changed")]
    AgentStatusChanged { id: String, status: String },

    /// Fires with `agent.status_changed{status:"errored"}` on a genai error
    /// (rate limit/5xx/auth/schema-reject), a missing provider key, a safety
    /// refusal, or an unrecoverable compaction failure; halted until
    /// `POST /agents/{id}/retry`.
    #[serde(rename = "agent_errored")]
    AgentErrored { id: String, error_message: String },

    /// Provider call failed. `retrying` = the executor is re-issuing it, so
    /// the agent is not halted; otherwise the turn ended on this error.
    #[serde(rename = "agent_provider_error")]
    AgentProviderError {
        id: String,
        detail: String,
        retrying: bool,
    },

    #[serde(rename = "workstream_dissolved")]
    WorkstreamDissolved { workstream: String },

    // compaction_started/completed lack the `agent_` prefix — don't normalize.
    #[serde(rename = "compaction_started")]
    AgentCompactionStarted {
        agent_id: String,
        #[serde(default)]
        token_count: Option<u64>,
    },

    #[serde(rename = "compaction_completed")]
    AgentCompactionCompleted {
        agent_id: String,
        /// 0 = the attempt changed nothing; history was not rewritten.
        #[serde(default)]
        summary_len: usize,
    },

    #[serde(rename = "compaction_failed")]
    AgentCompactionFailed {
        agent_id: String,
        #[serde(default)]
        reason: Option<String>,
    },

    /// Rows `seq >= from_seq` were deleted server-side; cached history for
    /// the agent is stale and must be refetched.
    #[serde(rename = "history_reverted")]
    AgentHistoryReverted { agent_id: String },

    #[serde(rename = "agent_stream_chunk")]
    AgentStreamChunk { agent_id: String, content: String },

    #[serde(rename = "agent_reasoning_chunk")]
    AgentReasoningChunk { agent_id: String, content: String },

    #[serde(rename = "agent_stream_end")]
    AgentStreamEnd { agent_id: String },

    #[serde(rename = "agent_interrupted")]
    AgentInterrupted {
        id: String,
        // Saturn also sends `cause`; visualizer doesn't differentiate, same badge.
    },

    /// Operator stop (`/stop`/`/stop-all`); `was_executing` predicts a following
    /// `agent.interrupted`. Status isn't flipped here — executor's post-turn
    /// cleanup handles Executing→Idle.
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
        /// Batched ask (2+ questions, one answer); empty for single-question asks.
        #[serde(default)]
        sub_questions: Vec<SubQuestion>,
        #[serde(default)]
        target_user: Option<String>,
        #[serde(default)]
        purpose: Option<String>,
    },

    #[serde(rename = "agent_ask_agent")]
    AgentAskAgent {
        #[serde(default)]
        exchange_id: Option<String>,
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
        #[serde(default)]
        exchange_id: Option<String>,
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
        /// `None` = reconcile-initiated (GitHub-side change, no acting user).
        #[serde(default)]
        by_user_id: Option<String>,
    },

    #[serde(rename = "github_disconnected")]
    GithubDisconnected {
        #[serde(default)]
        by_user_id: Option<String>,
    },

    #[serde(rename = "github_app_provisioned")]
    GithubAppProvisioned {
        owner_login: Option<String>,
        by_user_id: String,
    },

    #[serde(rename = "github_app_deprovisioned")]
    GithubAppDeprovisioned { by_user_id: String },

    #[serde(rename = "github_pat_updated")]
    GithubPatUpdated { login: String, by_user_id: String },

    #[serde(rename = "github_pat_cleared")]
    GithubPatCleared { by_user_id: String },

    #[serde(rename = "github_auth_mode_changed")]
    GithubAuthModeChanged { mode: String, by_user_id: String },

    #[serde(rename = "integration_created")]
    IntegrationCreated {
        agent_id: String,
        #[serde(default)]
        id: Option<String>,
    },

    #[serde(rename = "integration_updated")]
    IntegrationUpdated { id: String, agent_id: String },

    #[serde(rename = "integration_detached")]
    IntegrationDetached { id: String, agent_id: String },

    #[serde(rename = "integration_deleted")]
    IntegrationDeleted { id: String, agent_id: String },

    #[serde(rename = "integration_test_failed")]
    IntegrationTestFailed { reason: String },

    /// A remote MCP server waits for the user to click Authorize.
    #[serde(rename = "integration_authorization_required")]
    IntegrationAuthorizationRequired {
        id: String,
        agent_id: String,
        integration_name: String,
        #[serde(default)]
        inline: bool,
    },

    /// A trigger delivered a message to an agent or ephemeral fork.
    #[serde(rename = "trigger_fired")]
    TriggerFired {
        agent_id: String,
        #[serde(default)]
        kind: String,
        #[serde(default)]
        integration_id: Option<String>,
    },

    /// Fires only on actual pause flip (`POST /dispatcher/pause`);
    /// `paused_since` drives the live "paused Xm Ys" counter.
    #[serde(rename = "dispatcher_paused")]
    DispatcherPaused { paused_since: u64 },

    /// Fires only on actual resume flip; schedules due during the pause
    /// fire once on the next tick.
    #[serde(rename = "dispatcher_resumed")]
    DispatcherResumed,

    /// BYOK key set/removed; value never on the wire, visualizer flips the
    /// boolean inline.
    #[serde(rename = "provider_key_updated")]
    ProviderKeyUpdated {
        provider: String,
        kind: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Tier alias changed; `model` is `Some` on POST, `None` on DELETE
    /// (revert to default — refetch GET).
    #[serde(rename = "settings_tier_models_updated")]
    TierModelsUpdated {
        tier: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Default tier selector changed via `POST /settings/models/default`.
    #[serde(rename = "settings_default_tier_updated")]
    DefaultTierUpdated {
        tier: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Global default reasoning effort changed via `/settings/reasoning-effort`.
    #[serde(rename = "settings_reasoning_effort_updated")]
    ReasoningEffortUpdated {
        #[serde(default)]
        value: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Background Codex token refresh was rejected (400/401) and the stored
    /// credential latched needs-relogin; mounted Settings fail closed.
    #[serde(rename = "codex_auth_invalidated")]
    CodexAuthInvalidated {},

    /// Dispatchable model set may have shifted (fires alongside
    /// `provider_key.updated`); refetch `GET /models`.
    #[serde(rename = "models_updated")]
    ModelsUpdated {
        #[serde(default)]
        provider: String,
    },

    /// An agent gained or lost approved reach to a private host; refetch
    /// `GET /host-grants`. Carries the host only — the approved addresses
    /// stay out of a payload that fans out to every subscriber.
    #[serde(rename = "host_grant_granted")]
    HostGrantGranted {
        #[serde(default)]
        agent_id: String,
        #[serde(default)]
        host: String,
    },
    #[serde(rename = "host_grant_revoked")]
    HostGrantRevoked {
        #[serde(default)]
        agent_id: String,
        #[serde(default)]
        host: String,
    },

    /// A skill entered/left an agent's loadout (prompt-visibility set);
    /// refetch `GET /agents/{id}/skills`. `attached_by`: scout|self|user.
    /// Skill-body mutations are metadata-only invalidations, including
    /// operator/REST changes where there is no originating agent.
    #[serde(rename = "skill_created")]
    SkillCreated {
        agent_id: Option<String>,
        skill_name: String,
    },
    #[serde(rename = "skill_updated")]
    SkillUpdated {
        agent_id: Option<String>,
        skill_name: String,
    },
    #[serde(rename = "skill_deleted")]
    SkillDeleted {
        agent_id: Option<String>,
        skill_name: String,
    },

    #[serde(rename = "skill_invoked")]
    SkillInvoked {
        caller_id: String,
        fork_id: Option<String>,
    },

    #[serde(rename = "skill_attached")]
    SkillAttached {
        #[serde(default)]
        agent_id: String,
        #[serde(default)]
        skill_name: String,
        #[serde(default)]
        attached_by: String,
    },
    #[serde(rename = "skill_detached")]
    SkillDetached {
        #[serde(default)]
        agent_id: String,
        #[serde(default)]
        skill_name: String,
        #[serde(default)]
        detached_by: String,
    },

    /// Per-model context override set or removed via
    /// `/settings/model-context`; refetch the GET.
    #[serde(rename = "settings_model_context_updated")]
    ModelContextUpdated {
        #[serde(default)]
        model: String,
        #[serde(default)]
        set_by_user_id: String,
    },

    /// Auto-approval blocked a tool call; the agent already got the error.
    #[serde(rename = "tool_blocked")]
    ToolBlocked {
        agent_id: String,
        #[serde(default)]
        tool: String,
        #[serde(default)]
        reason: String,
    },

    /// Web-search key set/removed or provider selected via `/web-search`;
    /// key value never on the wire — refetch the GET for full status.
    #[serde(rename = "web_search_updated")]
    WebSearchUpdated {
        #[serde(default)]
        provider: String,
        #[serde(default)]
        kind: String,
        #[serde(default)]
        selected: Option<String>,
        #[serde(default)]
        set_by_user_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_invalidation_fails_a_connected_status_closed() {
        let before = super::super::CodexStatus {
            connected: true,
            plan: Some("plus".to_string()),
            models: vec!["gpt-5.5".to_string()],
            ..Default::default()
        };
        let after = status_after_auth_invalidation(Some(before.clone())).unwrap();
        assert!(after.needs_relogin, "authenticated actions must close");
        assert!(after.connected, "the credential row still exists");
        assert_eq!(after.plan, before.plan);
        assert_eq!(after.models, before.models);
    }

    #[test]
    fn codex_invalidation_is_idempotent_and_never_invents_a_status() {
        let once = status_after_auth_invalidation(Some(super::super::CodexStatus {
            connected: true,
            needs_relogin: true,
            ..Default::default()
        }));
        let twice = status_after_auth_invalidation(once.clone());
        assert_eq!(once, twice);
        assert_eq!(
            status_after_auth_invalidation::<super::super::CodexStatus>(None),
            None
        );
    }

    #[test]
    fn only_the_newest_codex_status_request_may_write() {
        let mut revision = CodexStatusRequestRevision::default();
        let stale = revision.begin();
        let current = revision.begin();
        assert!(!revision.is_current(stale));
        assert!(revision.is_current(current));
    }

    #[test]
    fn codex_reconnect_status_supersedes_a_pre_disconnect_read() {
        let mut cached = super::super::CodexStatus {
            connected: true,
            ..Default::default()
        };
        assert!(!cached.needs_relogin);
        let mut revision = CodexStatusRequestRevision::default();
        let pre_disconnect = revision.begin();
        let reconnect = revision.begin();
        assert!(!revision.is_current(pre_disconnect));
        assert!(revision.is_current(reconnect));
        // This is the status the reconnect reconciliation reads after a
        // missed non-replayed invalidation event.
        cached = super::super::CodexStatus {
            connected: true,
            needs_relogin: true,
            ..Default::default()
        };
        assert!(cached.needs_relogin);
    }

    #[test]
    fn codex_invalidation_supersedes_an_in_flight_sign_in_poll() {
        let mut revision = CodexStatusRequestRevision::default();
        let poll = revision.begin();
        let _invalidation = revision.begin();
        assert!(
            !revision.is_current(poll),
            "a pre-invalidation healthy poll response must not reopen Refresh"
        );
    }

    #[test]
    fn codex_auth_invalidated_deserializes_server_tag() {
        let event = serde_json::from_str::<SseEvent>(r#"{"type":"codex_auth_invalidated"}"#)
            .expect("the backend event must reach the mounted client");
        assert!(matches!(event, SseEvent::CodexAuthInvalidated {}));
    }

    #[test]
    fn integration_detached_deserializes_server_membership_event() {
        for actor in ["user", "agent"] {
            let event = serde_json::from_value::<SseEvent>(serde_json::json!({
                "type": "integration_detached",
                "id": "shared-integration",
                "agent_id": "detaching-agent",
                "kind": "http",
                "by": {"kind": actor, "id": "initiator"}
            }))
            .expect("the server detach event must reach the membership handler");
            match event {
                SseEvent::IntegrationDetached { id, agent_id } => {
                    assert_eq!(id, "shared-integration");
                    assert_eq!(agent_id, "detaching-agent");
                }
                other => panic!("wrong variant: {other:?}"),
            }
        }
        for missing in ["id", "agent_id"] {
            let mut event = serde_json::json!({
                "type": "integration_detached", "id": "shared", "agent_id": "target"
            });
            event.as_object_mut().unwrap().remove(missing);
            assert!(serde_json::from_value::<SseEvent>(event).is_err());
        }
    }

    #[test]
    fn agent_provider_error_deserializes_server_tag() {
        let json = r#"{"type":"agent_provider_error","id":"a1","detail":"503 UNAVAILABLE","retrying":true}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentProviderError {
                id,
                detail,
                retrying,
            } => {
                assert_eq!(id, "a1");
                assert_eq!(detail, "503 UNAVAILABLE");
                assert!(retrying, "a retried failure must not read as terminal");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn settings_tier_models_updated_deserializes_server_tag() {
        let json = r#"{"type":"settings_tier_models_updated","tier":"cheap","model":"haiku","set_by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::TierModelsUpdated {
                tier,
                model,
                set_by_user_id,
            } => {
                assert_eq!(tier, "cheap");
                assert_eq!(model.as_deref(), Some("haiku"));
                assert_eq!(set_by_user_id, "u1");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    // Renaming the serde tag would silently drop the event and leave stale
    // history after a revert; only EVENT_NAMES membership is pinned elsewhere.
    #[test]
    fn history_reverted_deserializes_from_the_wire_tag() {
        let json = r#"{"type":"history_reverted","agent_id":"a1","from_seq":4,"deleted":2}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentHistoryReverted { agent_id } => assert_eq!(agent_id, "a1"),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn compaction_completed_carries_the_summary_length() {
        // 0 means nothing was rewritten; the handler leans on it to leave the
        // reader's open history alone, so a dropped field would reset it.
        let json = r#"{"type":"compaction_completed","agent_id":"a1","summary_len":2400}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentCompactionCompleted {
                agent_id,
                summary_len,
            } => {
                assert_eq!(agent_id, "a1");
                assert_eq!(summary_len, 2400);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn compaction_started_carries_the_token_count() {
        let parse = |json| match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentCompactionStarted { token_count, .. } => token_count,
            other => panic!("wrong variant: {other:?}"),
        };
        let json = r#"{"type":"compaction_started","agent_id":"a1","token_count":143263}"#;
        assert_eq!(parse(json), Some(143_263));
        assert_eq!(
            parse(r#"{"type":"compaction_started","agent_id":"a1"}"#),
            None
        );
    }

    #[test]
    fn web_search_updated_deserializes_server_tag() {
        let json = r#"{"type":"web_search_updated","provider":"exa","kind":"key_set","selected":"exa","set_by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::WebSearchUpdated {
                provider,
                kind,
                selected,
                set_by_user_id,
            } => {
                assert_eq!(provider, "exa");
                assert_eq!(kind, "key_set");
                assert_eq!(selected.as_deref(), Some("exa"));
                assert_eq!(set_by_user_id, "u1");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn compaction_failed_deserializes_server_tag() {
        // The tag is the runtime's snake_case variant name, not the SSE event
        // name; the extra `reason` field must not break parsing. A typo here
        // silently re-latches the node's compaction ring.
        let json = r#"{"type":"compaction_failed","agent_id":"a1","reason":"refusal"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentCompactionFailed { agent_id, reason } => {
                assert_eq!(agent_id, "a1");
                assert_eq!(reason.as_deref(), Some("refusal"), "the toast needs it");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn tool_blocked_deserializes_server_tag() {
        let json = r#"{"type":"tool_blocked","agent_id":"a1","tool":"bash","summary":"rm -rf /","reason":"denied by rule","source":"rule","decision_id":"d1","created_at":1700000000}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::ToolBlocked {
                agent_id,
                tool,
                reason,
            } => {
                assert_eq!(agent_id, "a1");
                assert_eq!(tool, "bash");
                assert_eq!(reason, "denied by rule");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn web_search_updated_null_selected_deserializes() {
        let json = r#"{"type":"web_search_updated","provider":"tavily","kind":"key_removed","selected":null,"set_by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::WebSearchUpdated { selected, .. } => assert_eq!(selected, None),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn settings_tier_models_updated_delete_path_has_null_model() {
        let json = r#"{"type":"settings_tier_models_updated","tier":"powerful","model":null,"set_by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::TierModelsUpdated { tier, model, .. } => {
                assert_eq!(tier, "powerful");
                assert_eq!(model, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn settings_default_tier_updated_deserializes_server_tag() {
        let json =
            r#"{"type":"settings_default_tier_updated","tier":"normal","set_by_user_id":"u2"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::DefaultTierUpdated {
                tier,
                set_by_user_id,
            } => {
                assert_eq!(tier, "normal");
                assert_eq!(set_by_user_id, "u2");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn github_pat_updated_deserializes_server_tag() {
        let json = r#"{"type":"github_pat_updated","login":"octocat","by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::GithubPatUpdated { login, by_user_id } => {
                assert_eq!(login, "octocat");
                assert_eq!(by_user_id, "u1");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn github_pat_cleared_deserializes_server_tag() {
        let json = r#"{"type":"github_pat_cleared","by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::GithubPatCleared { by_user_id } => assert_eq!(by_user_id, "u1"),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn github_auth_mode_changed_deserializes_server_tag() {
        let json = r#"{"type":"github_auth_mode_changed","mode":"pat","by_user_id":"u1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::GithubAuthModeChanged { mode, by_user_id } => {
                assert_eq!(mode, "pat");
                assert_eq!(by_user_id, "u1");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn agent_terminated_carries_the_reason() {
        let json = r#"{"type":"agent_terminated","id":"a1","reason":"forced"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentTerminated { id, reason } => {
                assert_eq!(id, "a1");
                assert_eq!(reason.as_deref(), Some("forced"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn agent_terminated_without_reason_still_parses() {
        // Reason-less payloads must not drop the whole termination event.
        let json = r#"{"type":"agent_terminated","id":"a1"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::AgentTerminated { id, reason } => {
                assert_eq!(id, "a1");
                assert_eq!(reason, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn settings_reasoning_effort_updated_deserializes_server_tag() {
        let json =
            r#"{"type":"settings_reasoning_effort_updated","value":"high","set_by_user_id":"u3"}"#;
        match serde_json::from_str::<SseEvent>(json).unwrap() {
            SseEvent::ReasoningEffortUpdated {
                value,
                set_by_user_id,
            } => {
                assert_eq!(value, "high");
                assert_eq!(set_by_user_id, "u3");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }
    #[test]
    fn agent_updated_is_metadata_only_and_matches_runtime_wire() {
        let event: SseEvent =
            serde_json::from_str(r#"{"type":"agent_updated","id":"a1","title":"Committed name"}"#)
                .unwrap();
        assert!(matches!(&event, SseEvent::AgentUpdated { id, title }
            if id == "a1" && title == "Committed name"));
        // Same-title prompt edits still produce an invalidation event. The
        // DTO deliberately has no prompt/configuration fields to copy to drafts.
        assert!(
            serde_json::from_str::<SseEvent>(r#"{"type":"agent_updated","id":"a1"}"#,).is_err()
        );
    }
}

#[cfg(test)]
mod history_origin_wire_tests {
    use super::*;
    #[test]
    fn history_sse_retains_canonical_origin_and_identity() {
        let event: SseEvent = serde_json::from_value(serde_json::json!({"type":"agent_history_updated", "agent_id":"a", "entry":{"role":"Assistant", "from":"system", "origin":"tool_round_limit", "content":"100 rounds reached", "seq":42, "created_at":1.0}})).unwrap();
        let SseEvent::AgentHistoryUpdated { agent_id, entry } = event else {
            panic!("history update")
        };
        assert_eq!(agent_id, "a");
        assert_eq!(entry.seq, Some(42));
        assert_eq!(
            entry.origin,
            Some(crate::models::HistoryOrigin::ToolRoundLimit)
        );
    }
}

#[cfg(test)]
mod skill_mutation_wire_tests {
    use super::*;
    #[test]
    fn skill_body_invalidations_admit_operator_and_agent_origins_without_content() {
        for kind in ["skill_created", "skill_updated", "skill_deleted"] {
            for origin in [None, Some("agent-1")] {
                let event: SseEvent = serde_json::from_value(
                    serde_json::json!({"type":kind,"agent_id":origin,"skill_name":"review-build"}),
                )
                .unwrap();
                let (agent_id, skill_name) = match event {
                    SseEvent::SkillCreated {
                        agent_id,
                        skill_name,
                    }
                    | SseEvent::SkillUpdated {
                        agent_id,
                        skill_name,
                    }
                    | SseEvent::SkillDeleted {
                        agent_id,
                        skill_name,
                    } => (agent_id, skill_name),
                    _ => panic!("skill metadata mutation"),
                };
                assert_eq!(agent_id.as_deref(), origin);
                assert_eq!(skill_name, "review-build");
            }
        }
    }
}

#[cfg(test)]
mod claude_auth_tests {
    use super::*;
    #[test]
    fn invalidation_retires_old_reads_without_affecting_codex_revision() {
        let mut codex = CodexStatusRequestRevision::default();
        let codex_ticket = codex.begin();
        let mut revision = ClaudeStatusRequestRevision::default();
        let old = revision.begin();
        revision.invalidate();
        assert!(!revision.is_current(old));
        assert_eq!(revision.invalidation_epoch(), 1);
        assert!(codex.is_current(codex_ticket));
        let reconnect = revision.begin();
        assert!(revision.is_current(reconnect));
        assert_eq!(revision.invalidation_epoch(), 1);
    }
    #[test]
    fn event_closes_authenticated_controls_without_advertising_absent_route() {
        assert!(status_after_auth_invalidation::<super::super::ClaudeStatus>(None).is_none());
        let value = status_after_auth_invalidation(Some(super::super::ClaudeStatus {
            connected: true,
            models: vec!["anthropic::claude-test".into()],
            ..Default::default()
        }))
        .unwrap();
        assert!(value.connected && value.needs_relogin);
        assert_eq!(value.models.len(), 1);
        let event: SseEvent = serde_json::from_value(
            serde_json::json!({"type":"claude_auth_invalidated","reason":"expired"}),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod skill_invocation_wire_tests {
    use super::*;

    #[test]
    fn skill_invocation_identifies_fork_without_confusing_inline_use() {
        for fork in [None, Some("fork")] {
            let event: SseEvent = serde_json::from_value(serde_json::json!({
                "type":"skill_invoked", "caller_id":"atlas", "skill_name":"review-build",
                "ephemeral":fork.is_some(), "fork_id":fork
            }))
            .unwrap();
            assert!(
                matches!(event, SseEvent::SkillInvoked { caller_id, fork_id }
                if caller_id == "atlas" && fork_id.as_deref() == fork)
            );
        }
    }
}
