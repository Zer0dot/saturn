//! Run built-in tools, or whole executor turns, without a dispatcher.

use genai::adapter::AdapterKind;
use saturn::api::AppState;
use saturn::config::{Config, ResolvedTiers};
use saturn::credentials::CredentialKey;
use saturn::db::Agent;
use saturn::events::SystemEvent;
use saturn::executor::ExecutorContext;
use saturn::mcp::McpSupervisor;
use saturn::provider_keys::ProviderName;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

/// Owns what a `ToolContext` borrows. Override per call with
/// `ToolContext { workspace_dir: Some(dir), ..rig.ctx(agent_id) }`.
pub struct ToolRig {
    pub pool: SqlitePool,
    /// Tiers resolve from this once, at construction.
    pub config: Config,
    pub events: broadcast::Sender<SystemEvent>,
    tiers: ResolvedTiers,
    uploads: tempfile::TempDir,
    sandbox: saturn::tools::sandbox::SandboxPolicy,
    protected: saturn::tools::protected::ProtectedPaths,
    credential_key: CredentialKey,
    mcp: McpSupervisor,
    watchers: saturn::watcher::WatcherRuntime,
    interrupts: saturn::InterruptMap,
    parked: saturn::skills::sync_wait::SyncParked,
    namespaces: HashMap<String, (String, String)>,
}

impl ToolRig {
    pub fn new(pool: &SqlitePool) -> Self {
        Self::with_config(pool, super::test_config())
    }

    pub fn with_config(pool: &SqlitePool, config: Config) -> Self {
        Self {
            pool: pool.clone(),
            tiers: config.resolve_tiers().unwrap(),
            config,
            events: broadcast::channel(1024).0,
            uploads: tempfile::tempdir().unwrap(),
            sandbox: Default::default(),
            protected: Default::default(),
            credential_key: CredentialKey::from_secret(super::TEST_CREDENTIAL_KEY),
            mcp: McpSupervisor::new(pool.clone(), Default::default()),
            watchers: saturn::watcher::WatcherRuntime::new(),
            interrupts: Default::default(),
            parked: saturn::skills::sync_wait::new_parked(),
            namespaces: HashMap::new(),
        }
    }

    /// Context for `agent_id`: no workspace, integrations or GitHub; not a fork.
    pub fn ctx<'a>(&'a self, agent_id: &'a str) -> ToolContext<'a> {
        let config = &self.config;
        ToolContext {
            pool: &self.pool,
            agent_id,
            config: &config.tools,
            workspace: &config.workspace,
            limits: &config.limits,
            skills: &config.skills,
            mcp_config: &config.mcp,
            api: &config.api,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected,
            uploads_dir: self.uploads.path().to_str().unwrap(),
            injected_integrations: &[],
            resolved_tiers: &self.tiers,
            workspace_dir: None,
            shared_dir: None,
            github: None,
            github_config: &config.github,
            credential_key: &self.credential_key,
            mcp: &self.mcp,
            demos: Default::default(),
            mcp_namespace_map: &self.namespaces,
            ephemeral_parent_id: None,
            is_skill_scout: false,
            interrupt_map: &self.interrupts,
            sync_parked: &self.parked,
            watcher_runtime: &self.watchers,
        }
    }

    pub async fn run(&self, agent_id: &str, tool: &str, args: Value) -> ToolResult {
        execute_tool(&self.ctx(agent_id), tool, &args).await
    }
}

/// Runs one built-in tool as `agent_id` under [`super::test_config`].
pub async fn exec_tool(pool: &SqlitePool, agent_id: &str, name: &str, args: Value) -> ToolResult {
    ToolRig::new(pool).run(agent_id, name, args).await
}

/// [`exec_tool`] under `config` (e.g. a canvas id and skills dir).
pub async fn exec_tool_with(
    pool: &SqlitePool,
    agent_id: &str,
    config: &Config,
    name: &str,
    args: Value,
) -> ToolResult {
    ToolRig::with_config(pool, config.clone())
        .run(agent_id, name, args)
        .await
}

pub async fn exec_tool_with_events(
    pool: &SqlitePool,
    agent_id: &str,
    config: &Config,
    name: &str,
    args: Value,
    events: &broadcast::Sender<SystemEvent>,
) -> ToolResult {
    let rig = ToolRig {
        events: events.clone(),
        ..ToolRig::with_config(pool, config.clone())
    };
    rig.run(agent_id, name, args).await
}

/// Unwraps a tool outcome, panicking with the other variant's content.
pub trait ToolResultExt {
    fn ok(self) -> Value;
    fn err(self) -> String;
}

impl ToolResultExt for ToolResult {
    #[track_caller]
    fn ok(self) -> Value {
        match self {
            ToolResult::Success(value) => value,
            ToolResult::Error(error) => panic!("tool failed: {error}"),
            ToolResult::SuccessWithBinary(value, _) => panic!("binary tool result: {value}"),
        }
    }

    #[track_caller]
    fn err(self) -> String {
        match self {
            ToolResult::Error(error) => error,
            ToolResult::Success(value) | ToolResult::SuccessWithBinary(value, _) => {
                panic!("tool succeeded: {value}")
            }
        }
    }
}

/// Executor over `state` whose provider calls all go to `endpoint`; stores a
/// fixture key for `model`'s provider on `state` so the BYOK gate passes.
pub fn test_executor(state: &AppState, model: &str, endpoint: &str) -> ExecutorContext {
    let adapter = AdapterKind::from_model(model).expect("model names a provider");
    if let Some(provider) = ProviderName::from_adapter_kind(adapter) {
        let mut keys = state.provider_keys.write().unwrap();
        keys.set(provider, "test-key".into());
    }
    let sandbox = saturn::tools::sandbox::SandboxPolicy::from_config(&state.config.tools.sandbox);
    ExecutorContext {
        pool: state.pool.clone(),
        model: Arc::new(model.to_string()),
        reasoning_effort: Arc::new("off".into()),
        tools_config: state.config.tools.clone(),
        workspace_config: state.config.workspace.clone(),
        mcp_config: state.config.mcp.clone(),
        limits_config: state.config.limits.clone(),
        skills_config: state.config.skills.clone(),
        api_config: state.config.api.clone(),
        context_config: state.config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: state.config.uploads.dir.clone(),
        events: state.events.clone(),
        sandbox: Arc::new(sandbox.unwrap()),
        protected_paths: Arc::new(saturn::tools::protected::ProtectedPaths::from_config(&[])),
        client: super::llm_client(endpoint),
        resolved_tiers: Arc::new(state.tiers.read().unwrap().clone()),
        workspace_dir: None,
        shared_dir: None,
        credential_key: state.credential_key.clone(),
        mcp: state.mcp.clone(),
        demos: state.demos.clone(),
        interrupt_map: state.interrupt_map.clone(),
        provider_keys: state.provider_keys.clone(),
        models_overrides: state.models_overrides.clone(),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        watcher_runtime: state.watcher.clone(),
        github_config: state.config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Default::default(),
    }
}

/// Runs one turn of `agent`; panics if it errors or outlives 30 s.
pub async fn run_turn(ctx: &ExecutorContext, agent: &Agent) {
    let (_interrupt, rx) = tokio::sync::watch::channel(None);
    tokio::time::timeout(Duration::from_secs(30), ctx.execute(agent.clone(), rx))
        .await
        .expect("turn timed out")
        .expect("turn failed");
}
