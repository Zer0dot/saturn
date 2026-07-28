//! Executes a single agent turn: fetch message → build prompt → stream LLM
//! with tool loop → persist history → mark processed.

mod cleanup;
pub mod llm_retry;
mod message_builder;
mod prompt;
mod setup;
mod streaming;
mod utilities;

pub use setup::check_provider_key_required;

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
}

impl ExecutorContext {
    /// Mint (or reuse cached) a GitHub installation token + bot identity;
    /// `None` (unconfigured or mint failure) degrades to "no GitHub".
    async fn resolve_github_auth(&self, agent_id: &str) -> Option<crate::github_app::GithubAuth> {
        // No App = feature off; unreadable stored key degrades rather than mis-mints.
        let creds = match crate::github_app::resolve_app_credentials(
            &self.pool,
            &self.github_config,
            &self.credential_key,
        )
        .await
        {
            crate::github_app::Resolve::Resolved(c) => c,
            crate::github_app::Resolve::Unreadable => {
                tracing::warn!("GitHub App credentials unreadable; skipping GitHub auth this turn");
                return None;
            }
            crate::github_app::Resolve::NotProvisioned => return None,
        };
        let inst = db::get_github_installation(&self.pool)
            .await
            .ok()
            .flatten()?;

        // Scope = canvas pool ∪ agent extras; empty pool = full installation, unscoped.
        let pool = db::get_repo_pool(&self.pool).await.unwrap_or_default();
        let (repo_ids, effective_repos) = if pool.is_empty() {
            (Vec::new(), None)
        } else {
            let extras = db::get_agent_repo_extras(&self.pool, agent_id)
                .await
                .unwrap_or_default();
            // Union by id; collect display names for the prompt disclosure.
            let mut by_id: std::collections::BTreeMap<i64, String> =
                std::collections::BTreeMap::new();
            for r in pool.into_iter().chain(extras) {
                by_id.entry(r.id).or_insert(r.full_name);
            }
            let ids: Vec<i64> = by_id.keys().copied().collect();
            let names: Vec<String> = by_id.into_values().collect();
            (ids, Some(names))
        };

        let token = match self
            .github_token_cache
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
        })
    }
}

#[derive(Error, Debug)]
pub enum ExecutorError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {0}")]
    Llm(#[from] genai::Error),
    #[error("No message to process")]
    NoMessage,
    #[error("Tool error: {0}")]
    Tool(String),
    #[error("Compaction error: {0}")]
    Compaction(#[from] context::CompactionError),
    /// Pre-LLM gate: no BYOK key; dispatcher flips the agent to `Errored`.
    #[error("No provider key set for '{adapter}' — set one in /settings/provider-keys")]
    MissingProviderKey { adapter: String },
    /// Classifier decline (`stop_reason:"refusal"`, HTTP 200, empty content);
    /// terminal — any configured server-side fallback declined too.
    #[error("model '{model}' declined the request (safety refusal)")]
    Refusal { model: String },
}

impl ExecutorContext {
    /// Execute one turn for an agent: process a single message.
    pub async fn execute(
        &self,
        agent: Agent,
        mut interrupt_rx: watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    ) -> Result<(), ExecutorError> {
        info!(
            "Executing agent: {} ({}) [model={}]",
            agent.title, agent.id, self.model
        );

        // BYOK gate before the message locks so key-set + /retry re-dispatches cleanly.
        if let Some(err) = self.check_provider_key_or_error(&agent) {
            return Err(err);
        }

        let batch = self.fetch_message_and_setup(&agent).await?;

        let (history, token_count) =
            context::get_history_with_token_count(&self.pool, &agent.id).await?;
        let history = self
            .pre_turn_compaction(&agent.id, history, token_count)
            .await?;

        // Re-resolved every turn so connect/disconnect takes effect immediately.
        let github = self.resolve_github_auth(&agent.id).await;

        let mut messages = self
            .build_message_history(&agent, &batch, history, github.as_ref())
            .await?;

        let interrupted = self
            .run_tool_loop(&agent, &mut messages, &mut interrupt_rx, github.as_ref())
            .await?;

        self.post_turn_cleanup(&agent, &batch, interrupted).await
    }
}
