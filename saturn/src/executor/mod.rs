//! Executes a single agent turn: fetch message → build prompt → stream LLM
//! with tool loop → persist history → mark processed.

mod approval_gate;
pub use crate::authorization::lineage::recover_authorization;
pub use approval_gate::launch_classifiers;
mod cleanup;
mod communication_reply;
mod gif;
mod github_auth;
pub mod llm_retry;
mod message_builder;
mod png;
mod prompt;
pub(crate) mod prompt_cache;
mod setup;
mod streaming;
mod tool_approval_retry;
mod webp;
use streaming::TurnEnd;
mod utilities;
pub(crate) use utilities::is_truncation_notice;
#[cfg(test)]
pub(crate) use utilities::truncation_notice;

pub(crate) use github_auth::resolve_github_auth;
pub use setup::check_provider_key_required;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use setup::managed_probe;
pub(crate) use utilities::is_refusal_stop;
pub use utilities::{
    output_budget, output_reservation, provider_chat_options, routes_to_codex,
    with_openrouter_reasoning_off, OutputLimits, OutputPurpose, COMPACTION_MAX_OUTPUT_TOKENS,
    MIN_OUTPUT_TOKENS, TURN_MAX_OUTPUT_TOKENS,
};

/// System prompt for a default agent; `workspace_mode` picks isolated vs legacy.
pub fn render_default_system_prompt(workspace_mode: bool, uploads_dir: &str) -> String {
    use crate::db::AgentStatus;
    use std::path::Path;

    let agent = Agent {
        id: "preview".into(),
        title: "preview".into(),
        role: None,
        workstream: None,
        status: AgentStatus::Idle,
        last_activity: 0,
        parent_id: None,
        idle_timeout_secs: None,
        system_prompt: None,
        model: None,
        model_tier: None,
        reasoning_effort: None,
        created_at: 0,
        auto_terminate_after_callback: false,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
        skill_scout_model: None,
        skill_scout_reasoning_effort: None,
        tool_scout_model: None,
        tool_scout_reasoning_effort: None,
        approval_scout_model: None,
        approval_scout_reasoning_effort: None,
        avatar_path: None,
        avatar_source_path: None,
        avatar_transform: None,
    };

    let (workspace, shared) = if workspace_mode {
        (
            Some(Path::new("/workspace/agents/preview")),
            Some(Path::new("/workspace/shared")),
        )
    } else {
        (None, None)
    };
    message_builder::build_system_prompt(
        &agent,
        workspace,
        shared,
        &github_auth::GithubAccess::Unavailable,
        uploads_dir,
        false,
    )
}

use crate::config::{ContextConfig, ResolvedTiers, ToolsConfig};
use crate::context;
use crate::db::{self, Agent};
use crate::events::SystemEvent;
use crate::tools::protected::ProtectedPaths;
use crate::tools::sandbox::SandboxPolicy;
use genai::Client;
use sqlx::SqlitePool;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{broadcast, watch};
use tracing::info;

/// Shared dependencies for one agent execution; cheap to own (mostly Arc-backed).
pub struct ExecutorContext {
    pub pool: SqlitePool,
    pub model: Arc<String>,
    /// Reasoning effort (off/low/medium/high/xhigh/max); no-op for non-reasoning models.
    pub reasoning_effort: Arc<String>,
    pub tools_config: ToolsConfig,
    /// Workspace isolation settings, used to clean up per-agent worktrees on terminate.
    pub workspace_config: crate::config::WorkspaceConfig,
    /// MCP policy — command allowlist for the agent-callable `create_mcp_integration`.
    pub mcp_config: crate::config::McpConfig,
    /// Canvas-wide resource caps; spawn_agent enforces `max_persistent_agents`.
    pub limits_config: crate::config::LimitsConfig,
    /// Skill system config; used by skill tools and to gate the SKILLS section.
    pub skills_config: crate::config::SkillsConfig,
    /// HTTP API server config; `create_inbound_webhook` uses it to mint reachable URLs.
    pub api_config: crate::config::ApiConfig,
    pub context_config: ContextConfig,
    /// Model's own output cap from provider discovery; bounds the `max_tokens`
    /// reservation, which window headroom alone would let exceed it. `None` =
    /// undiscovered, so genai's model-aware default is used instead.
    pub max_output_tokens: Option<u32>,
    /// User's per-model output limit; wins over `max_output_tokens`.
    pub max_output_override: Option<u32>,
    pub uploads_dir: String,
    pub events: broadcast::Sender<SystemEvent>,
    pub sandbox: Arc<SandboxPolicy>,
    /// Paths that agents are forbidden to access via file tools.
    pub protected_paths: Arc<ProtectedPaths>,
    pub client: Client,
    /// Tier→model map for spawn_agent; snapshotted at dispatch, not mid-turn.
    pub resolved_tiers: Arc<ResolvedTiers>,
    /// Per-agent workspace directory (None = legacy shared workspace).
    pub workspace_dir: Option<std::path::PathBuf>,
    /// Shared workspace directory (None = legacy).
    pub shared_dir: Option<std::path::PathBuf>,
    /// Credential encryption key for tools that touch credentials directly (no AppState).
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    /// MCP supervisor for `create_mcp_integration` and `mcp_*` dispatch (Arc-backed).
    pub mcp: crate::mcp::McpSupervisor,
    pub demos: crate::api::demos::DemoRegistry,
    /// Per-agent interrupt channels; lifecycle signals dying agents on auto-terminate.
    pub interrupt_map: crate::InterruptMap,
    /// BYOK keys; pre-LLM gate flips the agent to `Errored` when the key is missing.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` overrides; gate skips custom-`api_key_env` models on empty slots.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    /// Per-model context overrides; size the judges' context windows.
    pub model_context: Arc<std::sync::RwLock<crate::config::ModelContextOverrides>>,
    /// Live discovered-model listing; pinned judges route only to listed ids.
    pub discovered_models: Arc<std::sync::RwLock<crate::model_discovery::DiscoveredModels>>,
    /// Per-agent skill-scout turn counter; in-memory, resets on restart.
    pub scout_tracker: crate::skills::scout::ScoutTracker,
    /// Frozen per-agent SKILLS section so the cached prompt prefix stays stable.
    pub skills_prompt_cache: crate::skills::prompt_cache::SkillsPromptCache,
    /// Callback ids parked by blocking `use_skill`; `send_message` skips the inbox
    /// delivery and the dispatcher excludes parked callers from concurrency counts.
    pub sync_parked: crate::skills::sync_wait::SyncParked,
    /// Watcher runtime handle; `delete_watcher` can cancel an in-flight poll.
    pub watcher_runtime: crate::watcher::WatcherRuntime,
    /// GitHub App config; read each turn to mint an installation token for bash's env.
    pub github_config: crate::config::GithubConfig,
    /// Process-lifetime cache for the canvas installation token, shared across turns.
    pub github_token_cache: crate::github_app::GithubTokenCache,
    /// Provider tokens per counted token for this agent's model; scales every
    /// window, threshold and tail into counted tokens.
    pub token_ratio: crate::context::calibration::TokenRatio,
    /// Model registry for resolving a pinned auto-mode second-layer model.
    pub config: Arc<crate::config::Config>,
    /// `selfhost.native`; auto-mode approval defaults on when set.
    pub selfhost_native: bool,
}

#[cfg(test)]
impl ExecutorContext {
    /// Every handle at its default, built from `config`.
    pub(crate) fn for_tests(pool: SqlitePool, config: crate::Config) -> Self {
        Self {
            pool: pool.clone(),
            model: Arc::new("test".into()),
            reasoning_effort: Arc::new("off".into()),
            tools_config: config.tools.clone(),
            workspace_config: Default::default(),
            mcp_config: config.mcp.clone(),
            limits_config: config.limits.clone(),
            skills_config: config.skills.clone(),
            api_config: config.api.clone(),
            context_config: config.context.clone(),
            max_output_tokens: None,
            max_output_override: None,
            uploads_dir: config.uploads.dir.clone(),
            events: broadcast::channel(64).0,
            sandbox: Default::default(),
            protected_paths: Default::default(),
            client: Client::new().expect("genai client builds"),
            resolved_tiers: Arc::new(config.resolve_tiers().unwrap()),
            workspace_dir: None,
            shared_dir: None,
            credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
                "disposable-test-key-00000000000000000000000",
            )),
            mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
            demos: Default::default(),
            interrupt_map: Default::default(),
            provider_keys: Arc::new(std::sync::RwLock::new(
                crate::provider_keys::ProviderKeys::empty(),
            )),
            models_overrides: Default::default(),
            model_context: Default::default(),
            discovered_models: Default::default(),
            scout_tracker: crate::skills::scout::new_tracker(),
            skills_prompt_cache: crate::skills::prompt_cache::new_cache(),
            sync_parked: crate::skills::sync_wait::new_parked(),
            watcher_runtime: crate::watcher::WatcherRuntime::new(),
            github_config: config.github.clone(),
            github_token_cache: crate::github_app::GithubTokenCache::new(),
            token_ratio: Default::default(),
            selfhost_native: false,
            config: Arc::new(config),
        }
    }
}

impl ExecutorContext {
    /// This turn's model with its provider's reports and the user's override.
    async fn media_target(&self) -> crate::media_capabilities::MediaTarget<'_> {
        let inputs = crate::config::MediaInputs::load(&self.pool, &self.config)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "Failed to load model input overrides");
                Default::default()
            });
        let overrides = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        inputs.target(&overrides, self.model.as_str())
    }

    /// Mint (or reuse cached) a GitHub credential + commit identity; an
    /// unconfigured App or a mint failure degrades to "no GitHub".
    async fn resolve_github_access(&self, agent_id: &str) -> github_auth::GithubAccess {
        github_auth::resolve_github_access(
            &self.pool,
            &self.credential_key,
            &self.github_config,
            &self.github_token_cache,
            agent_id,
        )
        .await
    }
}

#[derive(Error, Debug)]
pub enum ExecutorError {
    #[error("Context ingress: {0}")]
    Ingress(#[from] std::io::Error),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {}", llm_retry::error_detail(.0))]
    Llm(#[from] genai::Error),
    #[error("Turn interrupted: {cause:?}")]
    Interrupted {
        cause: crate::interrupt::InterruptCause,
    },
    #[error("No message to process")]
    NoMessage,
    #[error("Tool error: {0}")]
    Tool(String),
    #[error("{0}")]
    Attachment(String),
    #[error("Compaction error: {0}")]
    Compaction(#[from] context::CompactionError),
    #[error("Turn interrupted during compaction: {cause:?}")]
    InterruptedDuringCompaction {
        cause: crate::interrupt::InterruptCause,
    },
    /// Pre-LLM gate: no BYOK key; dispatcher flips the agent to `Errored`.
    #[error("No provider key set for '{adapter}' — set one in /settings/provider-keys")]
    MissingProviderKey { adapter: String },
    #[error("This provider was removed. Choose a different model for the agent or its tier, then retry.")]
    RetiredProvider,
    /// Classifier decline (`stop_reason:"refusal"`, HTTP 200, empty content);
    /// terminal — any configured server-side fallback declined too.
    #[error("model '{model}' declined the request (safety refusal)")]
    Refusal { model: String },
    /// No-End stream past the retry budget; halts like any exhausted budget.
    #[error("stream ended without a completion event after {attempts} attempts")]
    StreamTruncated { attempts: u32 },
}

impl<E: Into<ExecutorError>> From<llm_retry::RetryError<E>> for ExecutorError {
    fn from(error: llm_retry::RetryError<E>) -> Self {
        match error {
            llm_retry::RetryError::Failed(error) => error.into(),
            llm_retry::RetryError::Interrupted(cause) => Self::Interrupted { cause },
        }
    }
}

impl From<message_builder::AttachmentError> for ExecutorError {
    fn from(error: message_builder::AttachmentError) -> Self {
        Self::Attachment(error.to_string())
    }
}

impl ExecutorContext {
    pub(super) async fn retry_read<T, E, F, Fut>(
        &self,
        agent_id: &str,
        retry: &mut llm_retry::RetryState,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        operation: F,
    ) -> Result<T, ExecutorError>
    where
        E: std::fmt::Display + Into<ExecutorError>,
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        llm_retry::retry_operation(
            &self.pool,
            &self.events,
            agent_id,
            retry,
            interrupt_rx,
            llm_retry::RetryScope::Turn,
            operation,
        )
        .await
        .map_err(Into::into)
    }

    /// Execute one turn for an agent: process a single message.
    pub async fn execute(
        &self,
        agent: Agent,
        interrupt_rx: watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    ) -> Result<(), ExecutorError> {
        self.execute_batch(agent, interrupt_rx, None).await
    }

    pub async fn execute_claimed(
        &self,
        agent: Agent,
        interrupt_rx: watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        claim: db::DispatchClaim,
    ) -> Result<(), ExecutorError> {
        if claim.agent_id != agent.id {
            return Err(ExecutorError::NoMessage);
        }
        self.execute_batch(agent, interrupt_rx, Some(claim.messages))
            .await
    }

    async fn execute_batch(
        &self,
        agent: Agent,
        mut interrupt_rx: watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        accepted: Option<Vec<db::Message>>,
    ) -> Result<(), ExecutorError> {
        crate::interrupt::register_turn_model(&self.interrupt_map, &agent.id, self.model.as_str());
        self.token_ratio
            .restore(
                &self.pool,
                crate::context::calibration::reading_agent(&agent),
                self.model.as_str(),
            )
            .await;
        let ids = accepted
            .as_ref()
            .map(|messages| messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>());
        let mut retry = llm_retry::RetryState::default();
        let result = self
            .execute_batch_inner(&agent, &mut interrupt_rx, accepted, &mut retry)
            .await;
        crate::authorization::lineage::finish(&self.pool, &agent.id).await?;
        match result {
            Err(ExecutorError::Interrupted { cause }) => {
                self.emit_interrupt_notice(&agent.id, cause).await?;
                self.consume_if_stopped(&agent, cause, ids).await?;
                self.settle_fork_ask(&agent, &TurnEnd::Interrupted(cause))
                    .await?;
                Ok(())
            }
            other => other,
        }
    }

    /// Stop and termination consume the accepted (else next) batch unanswered.
    async fn consume_if_stopped(
        &self,
        agent: &Agent,
        cause: crate::interrupt::InterruptCause,
        ids: Option<Vec<String>>,
    ) -> Result<(), ExecutorError> {
        if !matches!(
            cause,
            crate::interrupt::InterruptCause::OperatorStop
                | crate::interrupt::InterruptCause::Terminated
        ) {
            return Ok(());
        }
        let ids = match ids {
            Some(ids) => ids,
            None => db::get_next_message_batch(&self.pool, &agent.id, agent.workstream.as_deref())
                .await?
                .into_iter()
                .map(|message| message.id)
                .collect(),
        };
        self.consume_messages(&agent.id, &ids).await
    }

    async fn execute_batch_inner(
        &self,
        agent: &Agent,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        accepted: Option<Vec<db::Message>>,
        retry: &mut llm_retry::RetryState,
    ) -> Result<(), ExecutorError> {
        info!(
            "Executing agent: {} ({}) [model={}]",
            agent.title, agent.id, self.model
        );
        let queued_control = { *interrupt_rx.borrow() };
        if let Some(cause) = queued_control {
            let ids = accepted.map(|messages| messages.into_iter().map(|m| m.id).collect());
            self.consume_if_stopped(agent, cause, ids).await?;
            self.emit_interrupt_notice(&agent.id, cause).await?;
            let mut end = TurnEnd::Interrupted(cause);
            self.settle_fork_ask(agent, &end).await?;
            return self
                .post_turn_cleanup(agent, &[], &mut end, interrupt_rx, retry)
                .await;
        }

        let mut batch = match accepted {
            Some(messages) => {
                self.retry_read(&agent.id, retry, interrupt_rx, || {
                    self.setup_messages(agent, messages.clone())
                })
                .await?
            }
            None => {
                self.fetch_message_and_setup(agent, retry, interrupt_rx)
                    .await?
            }
        };

        // Establish real/claimed work before publishing key-failure notices.
        // No delivery/history mutation has occurred; key repair leaves it queued.
        self.retry_read(&agent.id, retry, interrupt_rx, || async {
            self.check_provider_key_or_error(agent).map_or(Ok(()), Err)
        })
        .await?;

        let ids: Vec<_> = batch.iter().map(|item| item.message.id.as_str()).collect();
        let stopped = crate::authorization::lineage::start(
            &self.pool,
            &agent.id,
            &ids,
            self.selfhost_native,
            || self.approval_scouts(),
        )
        .await?;

        if !stopped.is_empty() {
            self.consume_messages(&agent.id, &stopped).await?;
            batch.retain(|item| !stopped.contains(&item.message.id));
            if batch.is_empty() {
                let end = TurnEnd::Interrupted(crate::interrupt::InterruptCause::OperatorStop);
                return self.settle_fork_ask(agent, &end).await;
            }
        }
        let (history, aggregate_projected) = self
            .load_provider_history(&agent.id, false, retry, interrupt_rx)
            .await?;
        let trigger = self.compaction_trigger(self.input_budget());
        let (history, tokens) = context::count_history_tokens_reaching(history, trigger).await;
        let tokens = tokens
            .unwrap_or(0)
            .max(if aggregate_projected { trigger } else { 0 });
        let history = match self
            .pre_turn_compaction_with_retry(&agent.id, tokens, Some(interrupt_rx), retry)
            .await
        {
            Ok(None) => history,
            Ok(Some(compacted)) => {
                self.provider_history(&agent.id, &compacted, retry, interrupt_rx)
                    .await?
            }
            // The in-turn guard will try bounded model-request recovery after
            // compaction; the authoritative history is not truncated.
            Err(ExecutorError::Compaction(context::CompactionError::SummaryInputTooLarge {
                ..
            })) => {
                self.load_provider_history(&agent.id, true, retry, interrupt_rx)
                    .await?
                    .0
            }
            Err(ExecutorError::InterruptedDuringCompaction { cause }) => {
                let history = self
                    .retry_read(&agent.id, retry, interrupt_rx, || {
                        db::get_history_messages(&self.pool, &agent.id)
                    })
                    .await?;
                let history = self
                    .provider_history(&agent.id, &history, retry, interrupt_rx)
                    .await?;
                let github = self.resolve_github_access(&agent.id).await;
                self.build_message_history(agent, &batch, history, &github, retry, interrupt_rx)
                    .await?;
                self.emit_interrupt_notice(&agent.id, cause).await?;
                let mut end = TurnEnd::Interrupted(cause);
                self.settle_fork_ask(agent, &end).await?;
                return self
                    .post_turn_cleanup(agent, &batch, &mut end, interrupt_rx, retry)
                    .await;
            }
            Err(error) => return Err(error),
        };

        // Yield deferred priority before resolving credentials for a stale turn.
        if let Some(cause) = llm_retry::latched_interrupt(interrupt_rx) {
            return Err(ExecutorError::Interrupted { cause });
        }

        // Re-resolved every turn so connect/disconnect takes effect immediately.
        let github = self.resolve_github_access(&agent.id).await;

        let (messages, appended, standing) = self
            .build_message_history(agent, &batch, history, &github, retry, interrupt_rx)
            .await?;

        // A prior attempt persisted and answered this batch before marking it
        // processed; an LLM call would end in that answer (prefill 400). The
        // delivery check excludes a later message's answer.
        if appended == 0 && utilities::batch_already_answered(&messages) {
            let batch_ids: Vec<String> = batch.iter().map(|i| i.message.id.clone()).collect();
            if !self
                .retry_read(&agent.id, retry, interrupt_rx, || {
                    db::has_delivery_after_batch(&self.pool, &agent.id, &batch_ids)
                })
                .await?
            {
                info!(
                    agent_id = %agent.id,
                    batch_len = batch.len(),
                    "Batch already persisted and answered by a prior attempt; skipping LLM call"
                );
                // The prior attempt may have died before delivering; the CAS
                // claim makes a second settle a no-op if it didn't.
                let mut end = TurnEnd::Answered(None);
                self.settle_fork_ask(agent, &end).await?;
                return self
                    .post_turn_cleanup(agent, &batch, &mut end, interrupt_rx, retry)
                    .await;
            }
        }

        let mut messages = context::Transcript::new(messages).await;
        let publisher = crate::ask_snapshot::Publisher::for_turn(
            &self.interrupt_map,
            &agent.id,
            agent.ephemeral_parent_id.as_deref(),
        );
        if let Some(view) = &publisher {
            view.publish(messages.shared());
        }

        let communication_reply = communication_reply::for_batch(&self.pool, agent, &batch).await;
        let mut end = self
            .run_tool_loop(
                (
                    agent,
                    tool_approval_retry::turn_user(agent, &batch),
                    communication_reply.as_ref(),
                    publisher.as_ref(),
                ),
                &mut messages,
                interrupt_rx,
                github.auth(),
                &standing,
                retry,
            )
            .await?;

        self.settle_fork_ask(agent, &end).await?;
        self.post_turn_cleanup(agent, &batch, &mut end, interrupt_rx, retry)
            .await
    }
}
