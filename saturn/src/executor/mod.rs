//! Executes a single agent turn: fetch message → build prompt → stream LLM
//! with tool loop → persist history → mark processed.

mod cleanup;
mod gif;
pub mod llm_retry;
mod message_builder;
mod png;
mod prompt;
mod setup;
mod streaming;
mod webp;
use streaming::TurnEnd;
mod utilities;

pub use setup::check_provider_key_required;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use setup::managed_probe;
pub(crate) use utilities::is_refusal_stop;
pub use utilities::{
    output_budget, provider_chat_options, COMPACTION_MAX_OUTPUT_TOKENS, TURN_MAX_OUTPUT_TOKENS,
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
        avatar_path: None,
        avatar_source_path: None,
        avatar_transform: None,
    };

    if workspace_mode {
        message_builder::build_system_prompt(
            &agent,
            Some(Path::new("/workspace/agents/preview")),
            Some(Path::new("/workspace/shared")),
            None,
            uploads_dir,
        )
    } else {
        message_builder::build_system_prompt(&agent, None, None, None, uploads_dir)
    }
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
    /// SQLite connection pool (Arc internally).
    pub pool: SqlitePool,
    /// Model identifier for LLM calls.
    pub model: Arc<String>,
    /// Reasoning effort (off/low/medium/high/xhigh/max); no-op for non-reasoning models.
    pub reasoning_effort: Arc<String>,
    /// Tool execution settings (max rounds, timeouts, etc.).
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
    /// Context window management settings (compaction thresholds).
    pub context_config: ContextConfig,
    /// Model's own output cap from provider discovery; bounds the `max_tokens`
    /// reservation, which window headroom alone would let exceed it. `None` =
    /// undiscovered, so genai's model-aware default is used instead.
    pub max_output_tokens: Option<u32>,
    /// Directory path for uploaded files.
    pub uploads_dir: String,
    /// Broadcast channel for SSE events.
    pub events: broadcast::Sender<SystemEvent>,
    /// Filesystem sandbox policy for tool execution.
    pub sandbox: Arc<SandboxPolicy>,
    /// Paths that agents are forbidden to access via file tools.
    pub protected_paths: Arc<ProtectedPaths>,
    /// genai client for LLM streaming.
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
}

impl ExecutorContext {
    /// Mint (or reuse cached) a GitHub credential + commit identity;
    /// `None` (unconfigured or mint failure) degrades to "no GitHub".
    async fn resolve_github_auth(&self, agent_id: &str) -> Option<crate::github_app::GithubAuth> {
        resolve_github_auth(
            &self.pool,
            &self.credential_key,
            &self.github_config,
            &self.github_token_cache,
            agent_id,
        )
        .await
    }
}

/// Resolve the agent's GitHub credential: an active PAT wins over the App;
/// otherwise mint (or reuse) an installation token scoped to pool ∪ extras.
pub(crate) async fn resolve_github_auth(
    pool: &sqlx::SqlitePool,
    credential_key: &crate::credentials::CredentialKey,
    github_config: &crate::config::GithubConfig,
    token_cache: &crate::github_app::GithubTokenCache,
    agent_id: &str,
) -> Option<crate::github_app::GithubAuth> {
    // Active PAT branch: the token IS the credential — no minting, no repo
    // scoping (a PAT can't be down-scoped). Undecryptable = no auth, never
    // an App fallback (which would act as a different identity).
    let pat_row = match db::get_github_pat(pool).await {
        Ok(p) => p,
        // Fail closed: a DB error must not fall through to the App identity.
        Err(e) => {
            tracing::warn!(error = %e, "failed to read GitHub PAT; skipping GitHub auth");
            return None;
        }
    };
    if let Some(pat) = pat_row {
        if pat.active {
            return match crate::credentials::decrypt(credential_key, &pat.enc_token) {
                Ok(token) => {
                    let bot_email = match pat.user_id {
                        Some(id) => format!("{}+{}@users.noreply.github.com", id, pat.login),
                        None => format!("{}@users.noreply.github.com", pat.login),
                    };
                    Some(crate::github_app::GithubAuth {
                        token,
                        account_login: pat.login.clone(),
                        bot_login: pat.login,
                        bot_email,
                        effective_repos: None,
                        pat: true,
                    })
                }
                Err(_) => {
                    tracing::warn!("GitHub PAT unreadable; skipping GitHub auth this turn");
                    None
                }
            };
        }
    }

    // The App installation is shared by every canvas, but the repo pool is
    // not: a canvas other than the default gets App tokens only for the
    // repos added to its own pool, and none while that pool is empty.
    if github_config.canvas_id != crate::db::DEFAULT_CANVAS_ID {
        match db::get_repo_pool(pool).await {
            Ok(repos) if !repos.is_empty() => {}
            Ok(_) => return None,
            Err(e) => {
                tracing::warn!(error = %e, "failed to read GitHub repo pool; skipping GitHub auth");
                return None;
            }
        }
    }

    // No App = feature off; unreadable stored key degrades rather than mis-mints.
    let creds =
        match crate::github_app::resolve_app_credentials(pool, github_config, credential_key).await
        {
            crate::github_app::Resolve::Resolved(c) => c,
            crate::github_app::Resolve::Unreadable => {
                tracing::warn!("GitHub App credentials unreadable; skipping GitHub auth this turn");
                return None;
            }
            crate::github_app::Resolve::NotProvisioned => return None,
        };
    let inst = db::get_github_installation(pool).await.ok().flatten()?;

    // Scope = canvas pool ∪ agent extras; only a successful empty pool is
    // full-installation scope. A read failure must not widen App authority.
    let repo_pool = match db::get_repo_pool(pool).await {
        Ok(pool) => pool,
        Err(e) => {
            tracing::warn!(error = %e, "failed to read GitHub repo pool; skipping GitHub auth");
            return None;
        }
    };
    let (repo_ids, effective_repos) = if repo_pool.is_empty() {
        (Vec::new(), None)
    } else {
        let extras = db::get_agent_repo_extras(pool, agent_id)
            .await
            .unwrap_or_default();
        // Union by id; collect display names for the prompt disclosure.
        let mut by_id: std::collections::BTreeMap<i64, String> = std::collections::BTreeMap::new();
        for r in repo_pool.into_iter().chain(extras) {
            by_id.entry(r.id).or_insert(r.full_name);
        }
        let ids: Vec<i64> = by_id.keys().copied().collect();
        let names: Vec<String> = by_id.into_values().collect();
        (ids, Some(names))
    };

    let token = match token_cache
        .get_or_mint(&creds, inst.installation_id, &repo_ids)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "failed to mint GitHub installation token");
            return None;
        }
    };
    // Bot commit email: `{id}+{login}@users.noreply...`, slug-only if id unknown.
    let bot_email = match inst.bot_user_id {
        Some(id) => format!("{}+{}@users.noreply.github.com", id, inst.bot_login),
        None => format!("{}@users.noreply.github.com", inst.bot_login),
    };
    Some(crate::github_app::GithubAuth {
        token,
        account_login: inst.account_login,
        bot_login: inst.bot_login,
        bot_email,
        effective_repos,
        pat: false,
    })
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
    #[error("Claude account sign-in is unavailable — reconnect Claude in Settings → Providers")]
    ClaudeSubscriptionUnavailable,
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
        match self
            .execute_batch_inner(&agent, &mut interrupt_rx, accepted, &mut retry)
            .await
        {
            Err(ExecutorError::Interrupted { cause }) => {
                self.emit_interrupt_notice(&agent.id, cause).await?;
                if matches!(
                    cause,
                    crate::interrupt::InterruptCause::OperatorStop
                        | crate::interrupt::InterruptCause::Terminated
                ) {
                    let ids = match ids {
                        Some(ids) => ids,
                        None => db::get_next_message_batch(
                            &self.pool,
                            &agent.id,
                            agent.workstream.as_deref(),
                        )
                        .await?
                        .into_iter()
                        .map(|message| message.id)
                        .collect(),
                    };
                    self.consume_messages(&agent.id, &ids).await?;
                }
                self.settle_fork_ask(&agent, &TurnEnd::Interrupted(cause))
                    .await?;
                Ok(())
            }
            other => other,
        }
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
            if matches!(
                cause,
                crate::interrupt::InterruptCause::OperatorStop
                    | crate::interrupt::InterruptCause::Terminated
            ) {
                let stopped = match accepted {
                    Some(messages) => messages,
                    None => {
                        db::get_next_message_batch(
                            &self.pool,
                            &agent.id,
                            agent.workstream.as_deref(),
                        )
                        .await?
                    }
                };
                let ids: Vec<String> = stopped.into_iter().map(|message| message.id).collect();
                self.consume_messages(&agent.id, &ids).await?;
            }
            self.emit_interrupt_notice(&agent.id, cause).await?;
            let mut end = TurnEnd::Interrupted(cause);
            self.settle_fork_ask(agent, &end).await?;
            return self
                .post_turn_cleanup(agent, &[], &mut end, interrupt_rx, retry)
                .await;
        }

        let batch = match accepted {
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

        let mut history = self
            .retry_read(&agent.id, retry, interrupt_rx, || {
                db::get_history_messages(&self.pool, &agent.id)
            })
            .await?;
        history = crate::context::reference_history_with_retry(
            &self.pool,
            &self.events,
            &agent.id,
            &history,
            Some(self.archive()),
            retry,
            interrupt_rx,
        )
        .await?;
        self.normalize_history_for_provider(&agent.id, &mut history);
        let aggregate_projected = self.bound_context(&mut history)?;
        let token_count = context::count_history_tokens(&history).max(if aggregate_projected {
            self.compaction_trigger()
        } else {
            0
        });
        let history = match self
            .pre_turn_compaction_with_retry(
                &agent.id,
                history,
                token_count,
                Some(interrupt_rx),
                retry,
            )
            .await
        {
            Ok(history) => history,
            // The in-turn guard will try bounded model-request recovery after
            // compaction; the authoritative history is not truncated.
            Err(ExecutorError::Compaction(context::CompactionError::SummaryInputTooLarge {
                ..
            })) => {
                self.reload_bounded_history(&agent.id, retry, interrupt_rx)
                    .await?
            }
            Err(ExecutorError::InterruptedDuringCompaction { cause }) => {
                let history = self
                    .retry_read(&agent.id, retry, interrupt_rx, || {
                        db::get_history_messages(&self.pool, &agent.id)
                    })
                    .await?;
                let github = self.resolve_github_auth(&agent.id).await;
                self.build_message_history(
                    agent,
                    &batch,
                    history,
                    github.as_ref(),
                    retry,
                    interrupt_rx,
                )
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

        // Re-resolved every turn so connect/disconnect takes effect immediately.
        let github = self.resolve_github_auth(&agent.id).await;

        let (mut messages, appended, standing) = self
            .build_message_history(agent, &batch, history, github.as_ref(), retry, interrupt_rx)
            .await?;

        // Re-dispatch of a batch a prior attempt fully persisted AND answered
        // (halt/crash struck before mark-processed): calling the LLM would
        // send a request ending in that assistant answer (prefill 400) and
        // generate a spurious extra turn. Mark processed and end. The
        // delivery check keeps a later message's answer (e.g. an
        // urgency-jumped priority turn) from being mistaken for this batch's.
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

        crate::ask_snapshot::publish(&self.interrupt_map, &agent.id, &messages);

        let mut end = self
            .run_tool_loop(
                agent,
                &mut messages,
                interrupt_rx,
                github.as_ref(),
                &standing,
                retry,
            )
            .await?;

        self.settle_fork_ask(agent, &end).await?;
        self.post_turn_cleanup(agent, &batch, &mut end, interrupt_rx, retry)
            .await
    }
}

#[cfg(test)]
mod github_auth_tests {
    use super::resolve_github_auth;
    use crate::credentials::CredentialKey;
    use crate::db;

    async fn test_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::DatabaseConfig {
            path: dir.path().join("t.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = crate::create_pool(&cfg).await.unwrap();
        crate::run_migrations(&pool).await.unwrap();
        (dir, pool)
    }

    fn key() -> CredentialKey {
        CredentialKey::from_secret("executor-github-test-secret")
    }

    #[tokio::test]
    async fn active_pat_wins_and_carries_owner_identity() {
        let (_d, pool) = test_pool().await;
        let k = key();
        let enc = crate::credentials::encrypt(&k, "ghp_test_token");
        db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
            .await
            .unwrap();

        let auth = resolve_github_auth(
            &pool,
            &k,
            &crate::config::GithubConfig::default(),
            &crate::github_app::GithubTokenCache::new(),
            "agent-1",
        )
        .await
        .expect("active PAT must resolve");
        assert_eq!(auth.token, "ghp_test_token");
        assert_eq!(auth.account_login, "octocat");
        assert_eq!(auth.bot_login, "octocat");
        assert_eq!(auth.bot_email, "7+octocat@users.noreply.github.com");
        assert!(auth.pat);
        // A PAT can't be down-scoped: always unrestricted.
        assert_eq!(auth.effective_repos, None);
    }

    #[tokio::test]
    async fn inactive_pat_falls_through_to_app_path() {
        let (_d, pool) = test_pool().await;
        let k = key();
        let enc = crate::credentials::encrypt(&k, "ghp_test_token");
        db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
            .await
            .unwrap();
        db::set_github_pat_active(&pool, false).await.unwrap();

        // No App provisioned either → no auth at all (NOT the inactive PAT).
        let auth = resolve_github_auth(
            &pool,
            &k,
            &crate::config::GithubConfig::default(),
            &crate::github_app::GithubTokenCache::new(),
            "agent-1",
        )
        .await;
        assert!(auth.is_none());
    }

    #[tokio::test]
    async fn undecryptable_active_pat_degrades_to_no_auth() {
        let (_d, pool) = test_pool().await;
        let other = CredentialKey::from_secret("some-other-instance-key");
        let enc = crate::credentials::encrypt(&other, "ghp_test_token");
        db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
            .await
            .unwrap();

        // Wrong key: must degrade to None, never fall back to App identity.
        let auth = resolve_github_auth(
            &pool,
            &key(),
            &crate::config::GithubConfig::default(),
            &crate::github_app::GithubTokenCache::new(),
            "agent-1",
        )
        .await;
        assert!(auth.is_none());
    }

    #[tokio::test]
    async fn pat_read_error_never_falls_through_to_app_identity() {
        let server = wiremock::MockServer::start().await;
        // expect(0): reaching the App branch would mint here and fail the test.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(
                r"^/app/installations/\d+/access_tokens$",
            ))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let (_d, pool) = test_pool().await;
        db::save_github_installation(
            &pool,
            42,
            "acme-org",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();
        // Break only the PAT read; the App path stays fully resolvable.
        sqlx::query("DROP TABLE github_pat")
            .execute(&pool)
            .await
            .unwrap();

        let cfg = crate::config::GithubConfig {
            app_id: Some("123456".into()),
            app_slug: Some("saturn-app".into()),
            private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
            api_base: server.uri(),
            ..Default::default()
        };
        let auth = resolve_github_auth(
            &pool,
            &key(),
            &cfg,
            &crate::github_app::GithubTokenCache::new(),
            "agent-1",
        )
        .await;
        assert!(auth.is_none(), "PAT read error must fail closed");
    }

    #[tokio::test]
    async fn repo_pool_read_error_never_mints_full_installation_token() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(
                r"^/app/installations/\d+/access_tokens$",
            ))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let (_d, pool) = test_pool().await;
        db::save_github_installation(
            &pool,
            42,
            "acme-org",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();
        // An unavailable pool must not be interpreted as an intentionally empty
        // pool, which would request a full-installation token.
        sqlx::query("DROP TABLE github_repo_pool")
            .execute(&pool)
            .await
            .unwrap();
        let cfg = crate::config::GithubConfig {
            app_id: Some("123456".into()),
            app_slug: Some("saturn-app".into()),
            private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
            api_base: server.uri(),
            ..Default::default()
        };
        let auth = resolve_github_auth(
            &pool,
            &key(),
            &cfg,
            &crate::github_app::GithubTokenCache::new(),
            "agent-1",
        )
        .await;
        assert!(auth.is_none(), "repo-pool read error must fail closed");
    }

    /// The App installation is host-wide but a new canvas must not inherit
    /// its repos: with nothing in its own pool it gets no App token. A PAT
    /// cannot be scoped and stays available on every canvas.
    #[tokio::test]
    async fn non_default_canvas_with_an_empty_pool_gets_no_app_token() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(
                r"^/app/installations/\d+/access_tokens$",
            ))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let cfg = crate::config::GithubConfig {
            app_id: Some("123456".into()),
            app_slug: Some("saturn-app".into()),
            private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
            api_base: server.uri(),
            canvas_id: "c-other".into(),
            ..Default::default()
        };
        let k = key();

        // App branch.
        let (_d, pool) = test_pool().await;
        db::save_github_installation(
            &pool,
            42,
            "acme-org",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();
        let cache = crate::github_app::GithubTokenCache::new();
        assert!(resolve_github_auth(&pool, &k, &cfg, &cache, "agent-1")
            .await
            .is_none());

        // An active PAT is used as on the default canvas.
        let enc = crate::credentials::encrypt(&k, "ghp_test_token");
        db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
            .await
            .unwrap();
        let auth = resolve_github_auth(&pool, &k, &cfg, &cache, "agent-1")
            .await
            .expect("PAT is available on every canvas");
        assert!(auth.pat);
        assert_eq!(auth.token, "ghp_test_token");
    }
}
