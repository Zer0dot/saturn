//! Tools available to agents, one module per tool. Shared machinery:
//! `registry` (the builtin tool table), `dispatch` (`execute_tool` router,
//! name validation, per-path file locks) and `args` (argument accessors).

pub(crate) mod agent_fs;
pub mod agent_ns;
mod args;
mod ask_agent;
mod ask_user;
pub(crate) mod attach_integration;
mod attach_skill;
pub(crate) mod bash;
mod bash_rtk;
mod browse_skills;
pub(crate) mod child_process;
mod create_http_integration;
mod create_inbound_webhook;
mod create_mcp_integration;
pub(crate) mod create_remote_mcp_integration;
pub mod create_schedule;
mod create_skill;
pub mod create_watcher;
mod defer_callback_reminders;
pub mod delete_http_integration;
mod delete_schedule;
mod delete_skill;
mod delete_watcher;
mod detach_skill;
pub(crate) mod discord_approval;
pub(crate) mod dispatch;
pub(crate) mod edit_file;
mod fork_skill;
mod get_timezone;
pub mod http_integration;
mod install_common_integration;
pub mod integration_auth;
mod integration_update;
mod list_common_integrations;
mod list_http_integrations;
mod list_pending_callbacks;
mod list_schedules;
mod list_watchers;
pub mod mcp_catalog;
pub(crate) mod native_exec;
pub mod oneshot;
pub mod processes;
pub mod protected;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod protected_build;
pub mod publish_app;
pub mod publish_scene;
pub mod read_file;
mod read_skill;
mod read_upload;
pub(crate) mod recommend_skill;
#[cfg(target_os = "linux")]
mod recursive_remove;
mod registry;
pub mod request_github_repo;
pub mod request_private_host;
pub mod sandbox;
mod search_agents;
mod search_files;
mod search_integrations;
mod send_message;
mod shell;
pub mod shell_sessions;
mod show_integrations;
mod skill_body;
mod skill_search;
mod spawn_agent;
pub mod ssrf_guard;
mod target_ref;
pub(crate) mod task_metadata;
#[cfg(test)]
pub(crate) mod test_rig;
mod tool_action;
mod tool_job;
mod tool_output;
pub(crate) mod tool_package;
mod uninstall_common_integration;
pub mod update_http_integration;
pub mod update_schedule;
mod update_skill;
mod update_watcher;
mod use_skill;
pub mod web_search;
#[cfg(target_os = "linux")]
mod worker_mount_policy;
mod workstream;
mod write_file;

pub(crate) fn recursive_remove_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        recursive_remove::available()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub use args::Args;
pub use dispatch::{execute_tool, validate_http_integration_tool_name};
pub(crate) use dispatch::{execute_tool_with_activity, DispatchState, Receipt, ToolActivity};
pub(crate) use dispatch::{file_lock, validate_tool_name};
pub use registry::{
    builtin_definitions, builtin_tool_names, get_tool_definitions, is_ephemeral_disabled, spec,
    Fork, Spec,
};

use crate::config::{ResolvedTiers, ToolsConfig};
use crate::credentials::CredentialKey;
use crate::db::Integration;
use crate::events::SystemEvent;
use crate::github_app::GithubAuth;
use crate::mcp::McpSupervisor;
use genai::chat::ContentPart;
use protected::ProtectedPaths;
use sandbox::SandboxPolicy;
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use tokio::sync::broadcast;

/// Context passed to every tool handler; built per-turn by the executor.
pub struct ToolContext<'a> {
    pub pool: &'a SqlitePool,
    pub agent_id: &'a str,
    pub config: &'a ToolsConfig,
    pub workspace: &'a crate::config::WorkspaceConfig,
    /// Canvas-wide caps; spawn_agent checks max_persistent_agents if enabled.
    pub limits: &'a crate::config::LimitsConfig,
    /// Skill system config; skill tools refuse when `enabled = false`.
    pub skills: &'a crate::config::SkillsConfig,
    /// command_allowlist policy used by create_mcp_integration's validator.
    pub mcp_config: &'a crate::config::McpConfig,
    /// HTTP API config; create_inbound_webhook mints reachable webhook URLs.
    pub api: &'a crate::config::ApiConfig,
    pub events: &'a broadcast::Sender<SystemEvent>,
    /// Landlock/sandbox-exec policy for filesystem isolation.
    pub sandbox: &'a SandboxPolicy,
    /// Deny-list for agent file tools, separate from sandbox; used in Docker.
    pub protected_paths: &'a ProtectedPaths,
    /// Directory for uploaded files, content-addressed by SHA-256 prefix.
    pub uploads_dir: &'a str,
    /// Integrations attached to this agent; unknown tool names dispatch to these
    /// as HTTP requests (`kind = "http"`).
    pub injected_integrations: &'a [Integration],
    /// Model tiers (cheap/normal/powerful) for spawn_agent's model arg.
    pub resolved_tiers: &'a ResolvedTiers,
    /// Per-agent workspace directory (None = legacy shared workspace).
    pub workspace_dir: Option<&'a std::path::Path>,
    /// Shared workspace directory (None = legacy).
    pub shared_dir: Option<&'a std::path::Path>,
    /// GitHub App auth, if connected; when present, bash gains `GH_TOKEN` and
    /// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars.
    pub github: Option<&'a GithubAuth>,
    /// GitHub App config; request_github_repo validates repos against it.
    pub github_config: &'a crate::config::GithubConfig,
    /// Credential encryption key: create_http_integration encrypts,
    /// http_integration::exec decrypts.
    pub credential_key: &'a CredentialKey,
    /// MCP supervisor: one long-lived child process per kind='mcp' integration;
    /// called via supervisor.call_tool from the mcp_* dispatch branch.
    pub mcp: &'a McpSupervisor,
    pub demos: crate::api::demos::DemoRegistry,
    /// Per-turn map: mcp_{integration}_{tool} → (integration_id, tool_name),
    /// built from injected_integrations to unpack namespaced tool calls.
    pub mcp_namespace_map: &'a HashMap<String, (String, String)>,
    /// `Some(target_id)` iff this is an ephemeral fork; used by tool gating and
    /// `spawn_agent`'s forced cascade flags.
    pub ephemeral_parent_id: Option<&'a str>,
    /// True iff a skill-scout fork; exempts its curation tools from the
    /// ephemeral deny-list (see `registry::Fork::Scout`).
    pub is_skill_scout: bool,
    /// Interrupt-signaling map: terminate-driving tools (auto-term, ephemeral
    /// cascade) signal here so the executor breaks at the next round boundary.
    pub interrupt_map: &'a crate::InterruptMap,
    /// Spawn-callback ids parked by a blocking use_skill caller; send_message's
    /// fulfill path checks this to skip redundant delivery for synced results.
    pub sync_parked: &'a crate::skills::sync_wait::SyncParked,
    /// Watcher runtime handle; lets `delete_watcher` cancel an in-flight poll so
    /// its subprocess tree reaps immediately instead of after `timeout_seconds`.
    pub watcher_runtime: &'a crate::watcher::WatcherRuntime,
}

pub enum ToolResult {
    Success(Value),
    /// Tool succeeded with JSON metadata plus binary content parts (e.g. images).
    SuccessWithBinary(Value, Vec<ContentPart>),
    Error(String),
}

/// A failed tool call; the text is exactly what the model sees.
#[derive(Debug, PartialEq, Eq)]
pub struct ToolError(pub String);

/// A JSON-only tool outcome; dispatch converts it into a `ToolResult`.
pub type ToolOut = Result<Value, ToolError>;

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self(message.to_string())
    }
}

impl From<sqlx::Error> for ToolError {
    fn from(error: sqlx::Error) -> Self {
        Self(format!("DB error: {error}"))
    }
}

impl From<ToolOut> for ToolResult {
    fn from(out: ToolOut) -> Self {
        match out {
            Ok(value) => Self::Success(value),
            Err(ToolError(message)) => Self::Error(message),
        }
    }
}
