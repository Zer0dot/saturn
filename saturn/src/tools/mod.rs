//! Tools available to agents.
//!
//! Each tool is implemented in its own module:
//! - spawn_agent: Create a new agent
//! - send_message: Queue a message to another agent
//! - search_agents: Find agents by title/role
//! - workstream: Enter, exit, and invite to workstreams
//! - bash: Execute shell commands
//! - read_file: Read files with hash tracking
//! - edit_file: Surgical find-and-replace with optimistic concurrency
//! - write_file: Create or overwrite files with optimistic concurrency
//! - search_web: Search the web via configurable providers
//!
//! The shared machinery lives in two sibling modules: `registry` (the
//! LLM-visible tool surface + ephemeral gating) and `dispatch` (the
//! `execute_tool` router, name validation, per-path file locks).

mod ask_agent;
mod ask_user;
mod attach_integration;
mod bash;
mod browse_skills;
mod create_http_integration;
mod create_inbound_webhook;
mod create_mcp_integration;
pub mod create_schedule;
mod create_skill;
pub mod create_watcher;
pub mod delete_http_integration;
mod delete_schedule;
mod delete_skill;
mod delete_watcher;
mod dispatch;
mod edit_file;
mod get_timezone;
pub mod http_integration;
mod install_common_integration;
pub mod integration_auth;
mod list_common_integrations;
mod list_http_integrations;
mod list_pending_callbacks;
mod list_schedules;
mod list_watchers;
pub mod mcp_catalog;
pub mod oneshot;
pub mod protected;
pub mod read_file;
mod read_skill;
mod read_upload;
mod registry;
pub mod request_github_repo;
pub mod sandbox;
mod search_agents;
mod search_integrations;
mod send_message;
mod spawn_agent;
pub mod ssrf_guard;
mod uninstall_common_integration;
pub mod update_http_integration;
pub mod update_schedule;
mod update_skill;
mod update_watcher;
mod use_skill;
pub mod web_search;
mod workstream;
mod write_file;

pub use dispatch::{execute_tool, validate_http_integration_tool_name};
pub(crate) use dispatch::{file_lock, validate_tool_name};
pub use registry::{
    builtin_tool_names, ephemeral_tool_denied, get_tool_definitions, is_ephemeral_disabled,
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

/// Context passed to every tool handler. Built per-turn by the executor and
/// threaded through `execute_tool`.
pub struct ToolContext<'a> {
    pub pool: &'a SqlitePool,
    pub agent_id: &'a str,
    pub config: &'a ToolsConfig,
    pub workspace: &'a crate::config::WorkspaceConfig,
    /// Canvas-wide caps. `spawn_agent` consults `max_persistent_agents` when
    /// `enabled = true` to refuse new spawns past the ceiling. Other tools
    /// don't need this today but it's plumbed through ToolContext anyway —
    /// future caps (max integrations, max watchers) live in the same struct.
    pub limits: &'a crate::config::LimitsConfig,
    /// Skill system config — `use_skill` / `browse_skills` / `read_skill`
    /// read the storage dir + caps from here. `enabled = false` makes those
    /// tools refuse.
    pub skills: &'a crate::config::SkillsConfig,
    /// MCP policy (`command_allowlist`). Threaded so `create_mcp_integration`'s
    /// validator can consult it without grabbing the full `Config`.
    pub mcp_config: &'a crate::config::McpConfig,
    /// HTTP API server config — `create_inbound_webhook` reads
    /// `external_base_url` and `host`/`port` from this to mint
    /// reachable webhook URLs.
    pub api: &'a crate::config::ApiConfig,
    pub events: &'a broadcast::Sender<SystemEvent>,
    /// Landlock/sandbox-exec policy for filesystem isolation.
    pub sandbox: &'a SandboxPolicy,
    /// Deny-list for agent file tools (separate from sandbox; used in Docker deployments).
    pub protected_paths: &'a ProtectedPaths,
    /// Directory where uploaded files are stored (content-addressed by SHA-256 prefix).
    pub uploads_dir: &'a str,
    /// Integrations connected to this agent; `execute_tool` dispatches unknown tool
    /// names to these as HTTP requests (for `kind = "http"`).
    pub injected_integrations: &'a [Integration],
    /// Resolved model tiers (cheap/normal/powerful) for spawn_agent's `model` param.
    pub resolved_tiers: &'a ResolvedTiers,
    /// Per-agent workspace directory (None = legacy shared workspace).
    pub workspace_dir: Option<&'a std::path::Path>,
    /// Shared workspace directory (None = legacy).
    pub shared_dir: Option<&'a std::path::Path>,
    /// Resolved GitHub App auth, if connected. When present, bash gains
    /// `GH_TOKEN` and `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars.
    pub github: Option<&'a GithubAuth>,
    /// GitHub App config — `request_github_repo` reads it to validate a
    /// requested repo against the installation before asking for approval.
    pub github_config: &'a crate::config::GithubConfig,
    /// Symmetric encryption key for credential storage. Used by
    /// `create_http_integration` (to encrypt user-supplied credentials at
    /// `ask_user` answer time) and `http_integration::exec` (to decrypt and apply
    /// at request time).
    pub credential_key: &'a CredentialKey,
    /// MCP supervisor — owns the long-lived child processes for each
    /// `kind='mcp'` integration. `create_mcp_integration` registers new
    /// servers; the `mcp_*` dispatch branch in `execute_tool` calls
    /// `supervisor.call_tool(...)`.
    pub mcp: &'a McpSupervisor,
    /// Per-turn MCP tool dispatch map: `mcp_{integration_name}_{tool_name}`
    /// → `(integration_id, original_tool_name)`. Built by the executor at
    /// turn start from `injected_integrations` filtered to kind='mcp'. The
    /// executor also injects the namespaced tool defs into `genai`'s tool
    /// list, so the LLM sees `mcp_telegram_send_message` and the dispatch
    /// here unpacks it back to a supervisor call.
    pub mcp_namespace_map: &'a HashMap<String, (String, String)>,
    /// `Some(target_id)` iff this agent is an ephemeral fork. Used by tool
    /// gating (`is_ephemeral_disabled`) and by the forced cascade flags on
    /// `spawn_agent`. None for persistent agents.
    pub ephemeral_parent_id: Option<&'a str>,
    /// True iff this agent is a skill-scout fork. Grants the narrow
    /// `create_skill` carve-out from the ephemeral deny-list (create only;
    /// update/delete stay denied). False for every non-scout agent.
    pub is_skill_scout: bool,
    /// Interrupt-signaling map. Tools that drive a terminate (auto-term on
    /// callback fulfillment, ephemeral cascade) signal the dying agent's
    /// watch channel through this so the executor breaks at the next
    /// round boundary instead of completing the in-flight batch.
    pub interrupt_map: &'a crate::InterruptMap,
    /// Spawn-callback ids currently awaited by a blocking `use_skill` caller.
    /// `use_skill` parks the calling agent here for the duration of a
    /// synchronous skill; `send_message`'s callback-fulfill path checks
    /// `contains(callback_id)` to skip the now-redundant inbox delivery
    /// (the caller is reading the result synchronously instead).
    pub sync_parked: &'a crate::skills::sync_wait::SyncParked,
    /// Watcher runtime handle (shared with the dispatcher + `AppState`). Lets
    /// `delete_watcher` cancel a deleted watcher's in-flight poll so its
    /// subprocess tree is reaped immediately rather than after `timeout_seconds`.
    pub watcher_runtime: &'a crate::watcher::WatcherRuntime,
}

/// Result of executing a tool.
pub enum ToolResult {
    Success(Value),
    /// Tool succeeded with JSON metadata plus binary content parts (e.g. images).
    SuccessWithBinary(Value, Vec<ContentPart>),
    Error(String),
}
