//! Executes a single agent turn.
//!
//! Flow:
//! 1. Load the next message from the agent's inbox
//! 2. Load conversation history (previous turns)
//! 3. Build a prompt with system context + history + current message
//! 4. Call the LLM with available tools
//! 5. If LLM returns tool calls, execute them and loop back to step 4
//! 6. When LLM returns no tool calls, save the turn to history
//! 7. Mark message as processed

mod cleanup;
mod message_builder;
mod prompt;
mod setup;
mod streaming;
mod utilities;

pub use setup::check_provider_key_required;

/// Render the system prompt as seen by a default unspecialized agent
/// (no role, no workstream, no GitHub connection). Useful for inspecting
/// what every fresh agent reads on every turn. `workspace_mode = true`
/// renders the isolated-workspace variant; `false` renders legacy mode.
/// `uploads_dir` is templated into the FILES block — pass the deployment's
/// resolved uploads path to preview the prompt that real agents see.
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

/// Shared dependencies for a single agent execution.
/// Cheap to own — most fields are Arc-backed handles; the rest are small configs.
pub struct ExecutorContext {
    /// SQLite connection pool (Arc internally).
    pub pool: SqlitePool,
    /// Model identifier for LLM calls.
    pub model: Arc<String>,
    /// Resolved reasoning effort for this turn (`off`/`low`/`medium`/`high`).
    /// Applied to the chat request; genai no-ops it for non-reasoning models.
    pub reasoning_effort: Arc<String>,
    /// Tool execution settings (max rounds, timeouts, etc.).
    pub tools_config: ToolsConfig,
    /// Workspace isolation settings (needed by lifecycle::terminate to clean
    /// up per-agent worktrees when an ephemeral child auto-terminates).
    pub workspace_config: crate::config::WorkspaceConfig,
    /// MCP policy — command allowlist for the agent-callable `create_mcp_integration`.
    pub mcp_config: crate::config::McpConfig,
    /// Canvas-wide resource caps. Threaded to `ToolContext` so the
    /// `spawn_agent` tool can refuse new spawns past `max_persistent_agents`.
    pub limits_config: crate::config::LimitsConfig,
    /// Skill system config — threaded to `ToolContext` for the skill tools and
    /// consulted by the executor to decide whether to inject the SKILLS section.
    pub skills_config: crate::config::SkillsConfig,
    /// HTTP API server config — `create_inbound_webhook` reads
    /// `external_base_url` + `host`/`port` from here to mint URLs the
    /// external sender can actually reach.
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
    /// Resolved model tiers for spawn_agent tool. Snapshot of the live
    /// `AppState.tiers` taken at dispatch time by the dispatcher; the
    /// value won't shift mid-turn even if the settings API mutates the
    /// source-of-truth. Next turn's dispatch re-snapshots.
    pub resolved_tiers: Arc<ResolvedTiers>,
    /// Per-agent workspace directory (None = legacy shared workspace).
    pub workspace_dir: Option<std::path::PathBuf>,
    /// Shared workspace directory (None = legacy).
    pub shared_dir: Option<std::path::PathBuf>,
    /// Credential encryption key. Threaded into `ToolContext` so tools that
    /// touch credentials (`create_http_integration`, HTTP request-time auth
    /// application) have access without going through `AppState`.
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    /// MCP supervisor. Threaded into `ToolContext` so
    /// `create_mcp_integration` can register servers and the `mcp_*`
    /// dispatch branch can call `supervisor.call_tool`. Cheap to clone
    /// (internally `Arc`-backed).
    pub mcp: crate::mcp::McpSupervisor,
    /// Per-agent interrupt-signaling map. Threaded through so that when a
    /// tool call triggers an auto-terminate (e.g. ephemeral fork fulfilling
    /// its spawn callback), the lifecycle path can signal the dying agent's
    /// interrupt channel — closing the gap between status flip and the
    /// executor's next pre-LLM check.
    pub interrupt_map: crate::InterruptMap,
    /// BYOK provider keys store. Read by the pre-LLM gate to verify the
    /// resolved adapter has a key set before dispatching to genai, so the
    /// agent flips to `Errored` with an actionable reason instead of
    /// getting a generic `NoAuthData` from the provider client.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` override map — same instance the resolver closure
    /// captured. Threaded into the gate so a model with a custom
    /// `api_key_env` (operator routing through a built-in adapter shape
    /// to a different provider) is not false-halted just because the
    /// matched BYOK slot is empty.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    /// Shared skill-scout fire tracker (activity-gated per-turn counter).
    /// Cloned from the dispatcher; the post-turn hook ticks it and may dispatch
    /// a scout fork. In-memory — resets on restart by design.
    pub scout_tracker: crate::skills::scout::ScoutTracker,
    /// Per-agent freeze of the Level-1 SKILLS system-prompt section. Cloned
    /// from the dispatcher; keeps the cached prompt prefix stable when skills
    /// are authored mid-conversation. In-memory — resets on restart.
    pub skills_prompt_cache: crate::skills::prompt_cache::SkillsPromptCache,
    /// Spawn-callback ids currently awaited by a blocking (synchronous)
    /// `use_skill` caller. Threaded to `ToolContext` so `use_skill` can park
    /// itself and `send_message` can suppress the redundant inbox delivery;
    /// shared with the dispatcher, which subtracts its length from the
    /// executing count so parked callers don't consume concurrency slots.
    pub sync_parked: crate::skills::sync_wait::SyncParked,
    /// Watcher runtime handle (shared with the dispatcher + `AppState`).
    /// Threaded to `ToolContext` so `delete_watcher` can cancel a deleted
    /// watcher's in-flight poll. Cheap to clone (Arc-backed internals).
    pub watcher_runtime: crate::watcher::WatcherRuntime,
    /// GitHub App config (app id, slug, private key, base URLs). Read each turn
    /// to mint an installation token for the bash tool's GitHub env.
    pub github_config: crate::config::GithubConfig,
    /// Process-lifetime cache for the canvas installation token, shared with
    /// every other agent turn so concurrent agents reuse one minted token.
    pub github_token_cache: crate::github_app::GithubTokenCache,
}

impl ExecutorContext {
    /// Resolve GitHub App auth for this turn: read the installation row and mint
    /// (or reuse a cached) installation access token, plus the bot commit
    /// identity. Returns `None` when no App is configured/connected, or when
    /// minting fails — a transient GitHub problem degrades the turn to "no
    /// GitHub" rather than failing the whole turn.
    async fn resolve_github_auth(&self, agent_id: &str) -> Option<crate::github_app::GithubAuth> {
        // Resolve the App identity + signing key (DB registration or config/env).
        // No App provisioned → feature off; an unreadable stored key degrades the
        // turn to "no GitHub" rather than minting as the wrong App.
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

        // Effective scope = canvas pool ∪ this agent's extras. An empty canvas
        // pool means "full installation", so extras are already subsumed and
        // the token stays unscoped. Read every turn so pool/extra edits take
        // effect next turn.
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
        // GitHub App bot commits use a `{id}+{login}@users.noreply.github.com`
        // address; fall back to a slug-only noreply if the bot id is unknown.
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
    /// Pre-LLM gate fired: the resolved model's adapter has no captured
    /// BYOK key in `ProviderKeys`. Dispatcher catches this alongside `Llm`
    /// and routes through `halt_agent_on_llm_error` so the agent flips to
    /// `Errored` with the displayed message — UI can offer a deep link to
    /// `/settings/provider-keys`.
    #[error("No provider key set for '{adapter}' — set one in /settings/provider-keys")]
    MissingProviderKey { adapter: String },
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

        // Pre-LLM BYOK gate: resolve adapter for the agent's model, look up
        // the captured key in `ProviderKeys`. If the slot is empty, fail
        // fast with a clear message — the dispatcher routes it through
        // `halt_agent_on_llm_error` so the agent transitions to `Errored`
        // with the same UX as a real provider auth failure. Catches the
        // missing-key case before genai's `NoAuthData` round-trip and
        // before the inbox message is locked, so re-dispatch after the
        // operator sets a key (and clears `Errored` via /retry) just
        // works.
        if let Some(err) = self.check_provider_key_or_error(&agent) {
            return Err(err);
        }

        let (message, user_parts, from_label) = self.fetch_message_and_setup(&agent).await?;

        let (history, token_count) =
            context::get_history_with_token_count(&self.pool, &agent.id).await?;
        let history = self
            .pre_turn_compaction(&agent.id, history, token_count)
            .await?;

        // Resolve GitHub App auth, if connected — minting (or reusing a cached)
        // installation token. Re-resolved every turn so connect/disconnect takes
        // effect on the next message without restarting the agent.
        let github = self.resolve_github_auth(&agent.id).await;

        let mut messages = self
            .build_message_history(
                &agent,
                &message,
                user_parts,
                &from_label,
                history,
                github.as_ref(),
            )
            .await?;

        let interrupted = self
            .run_tool_loop(&agent, &mut messages, &mut interrupt_rx, github.as_ref())
            .await?;

        self.post_turn_cleanup(&agent, &message, interrupted).await
    }
}
