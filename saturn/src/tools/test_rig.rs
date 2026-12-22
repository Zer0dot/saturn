//! Owns what a `ToolContext` borrows, for inline tool tests. Override per
//! call with `ToolContext { workspace_dir: Some(dir), ..rig.ctx(agent_id) }`.

use super::protected::ProtectedPaths;
use super::sandbox::SandboxPolicy;
use super::{execute_tool, ToolContext, ToolError, ToolOut, ToolResult};
use crate::config::{Config, ResolvedTiers};
use crate::credentials::CredentialKey;
use crate::events::SystemEvent;
use serde_json::Value;
use sqlx::SqlitePool;
use std::borrow::Borrow;
use std::collections::HashMap;
use tokio::sync::broadcast;

pub(crate) struct Rig {
    pub pool: SqlitePool,
    /// Tiers resolve from this once, at construction.
    pub config: Config,
    pub sandbox: SandboxPolicy,
    pub protected: ProtectedPaths,
    tiers: ResolvedTiers,
    pub events: broadcast::Sender<SystemEvent>,
    key: CredentialKey,
    pub mcp: crate::mcp::McpSupervisor,
    namespaces: HashMap<String, (String, String)>,
    pub interrupts: crate::InterruptMap,
    parked: crate::skills::sync_wait::SyncParked,
    watchers: crate::watcher::WatcherRuntime,
}

impl Rig {
    /// A default-config rig over its own in-memory database.
    pub async fn empty() -> Self {
        Self::new(&crate::test_support::pool().await)
    }

    pub fn new(pool: &SqlitePool) -> Self {
        Self::with_config(pool, Config::default())
    }

    pub fn with_config(pool: &SqlitePool, config: Config) -> Self {
        Self {
            pool: pool.clone(),
            tiers: config.resolve_tiers().unwrap(),
            config,
            sandbox: Default::default(),
            protected: Default::default(),
            events: broadcast::channel(64).0,
            key: CredentialKey::from_secret("synthetic tool test key"),
            mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
            namespaces: HashMap::new(),
            interrupts: Default::default(),
            parked: crate::skills::sync_wait::new_parked(),
            watchers: crate::watcher::WatcherRuntime::new(),
        }
    }

    /// Replaces the protected set with `paths`.
    pub fn protecting(mut self, paths: &[&std::path::Path]) -> Self {
        let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        self.protected = ProtectedPaths::from_config(&paths);
        self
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
            uploads_dir: &config.uploads.dir,
            injected_integrations: &[],
            resolved_tiers: &self.tiers,
            workspace_dir: None,
            shared_dir: None,
            github: None,
            github_config: &config.github,
            credential_key: &self.key,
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

    /// Dispatches `tool` as `agent_id`; panics on a binary result.
    pub async fn run(&self, agent_id: &str, tool: &str, args: impl Borrow<Value>) -> ToolOut {
        match execute_tool(&self.ctx(agent_id), tool, args.borrow()).await {
            ToolResult::Success(value) => Ok(value),
            ToolResult::Error(message) => Err(ToolError(message)),
            ToolResult::SuccessWithBinary(value, _) => panic!("binary tool result: {value}"),
        }
    }
}

/// The success payload; panics with the error otherwise.
pub(crate) fn ok(result: impl Into<ToolResult>) -> Value {
    match result.into() {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("tool failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary result"),
    }
}

/// The error text; panics if the tool succeeded.
pub(crate) fn err(result: impl Into<ToolResult>) -> String {
    match result.into() {
        ToolResult::Error(error) => error,
        _ => panic!("tool unexpectedly succeeded"),
    }
}

/// Whether `pid` exits within three seconds; reaping by init is asynchronous.
pub(crate) async fn gone(pid: i32) -> bool {
    for _ in 0..150 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}
