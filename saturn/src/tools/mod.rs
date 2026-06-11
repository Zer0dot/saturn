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

use crate::config::{ResolvedTiers, ToolsConfig};
use crate::credentials::CredentialKey;
use crate::db::{GithubConnection, Integration};
use crate::events::SystemEvent;
use crate::mcp::McpSupervisor;
use genai::chat::{ContentPart, Tool};
use protected::ProtectedPaths;
use sandbox::SandboxPolicy;
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::broadcast;
use tokio::sync::Mutex as AsyncMutex;

type FileLocks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;
static FILE_LOCKS: OnceLock<FileLocks> = OnceLock::new();

/// Validate that a tool name is safe for LLM function calling. Must be
/// non-empty, max 64 chars, alphanumeric + underscores + hyphens only.
/// Used by all entry points that mint a new agent-callable tool name —
/// `/agents/{id}/integrations` POST and the `create_http_integration`
/// agent tool.
///
/// **Reserved prefix:** `mcp_` is reserved for MCP-server tool dispatch.
/// `create_mcp_integration` namespaces server tools as `mcp_<name>_<tool>`;
/// allowing an HTTP integration to mint a tool starting with `mcp_` would
/// shadow the MCP dispatch path in `execute_tool`. Reject at the validation
/// boundary rather than waiting for runtime confusion.
pub(crate) fn validate_tool_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("tool_name must not be empty");
    }
    if name.len() > 64 {
        return Err("tool_name must be 64 characters or fewer");
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        return Err(
            "tool_name must contain only alphanumeric characters, underscores, and hyphens",
        );
    }
    if name.starts_with("mcp_") {
        return Err("tool_name prefix 'mcp_' is reserved for MCP integrations");
    }
    Ok(())
}

/// Validate an HTTP integration's tool_name against format rules + the
/// built-in tool list + the per-agent existing-integration list. Used
/// by both the REST POST path and the create_http_integration agent
/// tool to keep their validation rules in lockstep — divergence here
/// previously let an agent mint two integrations with the same
/// tool_name via REST while the agent-tool path correctly rejected the
/// second one.
pub async fn validate_http_integration_tool_name(
    pool: &SqlitePool,
    agent_id: &str,
    tool_name: &str,
) -> Result<(), String> {
    if let Err(msg) = validate_tool_name(tool_name) {
        return Err(msg.to_string());
    }
    if builtin_tool_names().contains(&tool_name) {
        return Err(format!(
            "Tool name '{}' collides with a built-in tool",
            tool_name
        ));
    }
    // Per-agent collision check — the LLM dispatch table can't tolerate
    // two injected tools sharing a name; the second silently shadows the
    // first.
    if let Ok(existing) = crate::db::get_integrations_for_agent(pool, agent_id).await {
        for existing_int in &existing {
            let existing_name = existing_int
                .config
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if existing_name == tool_name {
                return Err(format!(
                    "You already have an integration with tool_name '{}'",
                    tool_name
                ));
            }
        }
    }
    Ok(())
}

/// Get or create a per-path async mutex for serializing file writes.
/// Bounded growth: every time the map size hits a multiple of 64, sweep
/// entries whose only remaining holder is the map itself.
pub(crate) fn file_lock(path: &str) -> Arc<AsyncMutex<()>> {
    let locks = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap();
    let arc = map
        .entry(path.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone();
    if map.len().is_multiple_of(64) {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    arc
}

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
    /// Connected GitHub account, if any. When present, bash gains `GH_TOKEN`
    /// and `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars.
    pub github: Option<&'a GithubConnection>,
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

/// Get all tool definitions for the LLM.
pub fn get_tool_definitions() -> Vec<Tool> {
    vec![
        spawn_agent::tool(),
        send_message::tool(),
        search_agents::tool(),
        ask_user::tool(),
        ask_agent::tool(),
        list_pending_callbacks::tool(),
        workstream::enter_tool(),
        workstream::exit_tool(),
        workstream::invite_tool(),
        bash::tool(),
        read_file::tool(),
        read_upload::tool(),
        edit_file::tool(),
        write_file::tool(),
        web_search::tool(),
        search_integrations::tool(),
        attach_integration::tool(),
        create_http_integration::tool(),
        list_http_integrations::tool(),
        update_http_integration::tool(),
        delete_http_integration::tool(),
        create_inbound_webhook::tool(),
        create_mcp_integration::tool(),
        create_schedule::tool(),
        list_schedules::tool(),
        update_schedule::tool(),
        delete_schedule::tool(),
        create_watcher::tool(),
        list_watchers::tool(),
        update_watcher::tool(),
        delete_watcher::tool(),
        list_common_integrations::tool(),
        install_common_integration::tool(),
        uninstall_common_integration::tool(),
        get_timezone::tool(),
        use_skill::tool(),
        browse_skills::tool(),
        read_skill::tool(),
        create_skill::tool(),
        update_skill::tool(),
        delete_skill::tool(),
    ]
}

/// Built-in tool names for collision checking.
pub fn builtin_tool_names() -> &'static [&'static str] {
    &[
        "spawn_agent",
        "send_message",
        "search_agents",
        "ask_user",
        "ask_agent",
        "list_pending_callbacks",
        "enter_workstream",
        "exit_workstream",
        "invite_to_workstream",
        "bash",
        "read_file",
        "read_upload",
        "edit_file",
        "write_file",
        "search_web",
        "search_integrations",
        "attach_integration",
        "create_http_integration",
        "list_http_integrations",
        "update_http_integration",
        "delete_http_integration",
        "create_inbound_webhook",
        "create_mcp_integration",
        "create_schedule",
        "list_schedules",
        "update_schedule",
        "delete_schedule",
        "create_watcher",
        "list_watchers",
        "update_watcher",
        "delete_watcher",
        "list_common_integrations",
        "install_common_integration",
        "uninstall_common_integration",
        "get_timezone",
        "use_skill",
        "browse_skills",
        "read_skill",
        "create_skill",
        "update_skill",
        "delete_skill",
    ]
}

/// True if `name` is a builtin tool that ephemeral forks must NOT execute.
/// The advertised tool list still includes these so the prompt-cache prefix
/// stays stable between persistent and ephemeral callers — `get_tool_definitions`
/// returns the same set regardless. The actual gate is here, applied in
/// `execute_tool`: if a fork's LLM picks a disabled tool, dispatch refuses with
/// an explanation rather than running it. NORMS guidance plus the fork-marker
/// row in agent_history shape the LLM away from these in the first place; this
/// is the safety net for the rare misroute.
///
/// Gated tools are those that mutate canvas state (write_file, edit_file,
/// integration/schedule/watcher CRUD, workstream membership) or hand work to
/// the user (ask_user — the fork won't survive to use the answer).
pub fn is_ephemeral_disabled(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "ask_user"
            | "enter_workstream"
            | "exit_workstream"
            | "invite_to_workstream"
            | "attach_integration"
            | "create_http_integration"
            | "update_http_integration"
            | "delete_http_integration"
            | "list_http_integrations"
            | "create_inbound_webhook"
            | "create_mcp_integration"
            | "list_common_integrations"
            | "install_common_integration"
            | "uninstall_common_integration"
            | "create_schedule"
            | "update_schedule"
            | "delete_schedule"
            | "list_schedules"
            | "create_watcher"
            | "update_watcher"
            | "delete_watcher"
            | "list_watchers"
            // A skill-execution fork must not invoke another skill — no
            // fork-of-fork. Mirrors ask_agent rejecting ephemeral targets.
            // browse_skills / read_skill stay available (read-only).
            | "use_skill"
            // Skill authoring mutates canvas state — the persistent agent
            // authors/edits/deletes, not a one-turn fork.
            | "create_skill"
            | "update_skill"
            | "delete_skill"
    )
}

/// Whether `name` is denied to the current caller given its ephemeral status.
/// Forks are denied state-mutating tools (`is_ephemeral_disabled`) with ONE
/// carve-out: a skill-scout fork MAY `create_skill` — it authors on its
/// parent's behalf, which is its whole purpose. Every other gated tool,
/// including `update_skill`/`delete_skill`, stays denied even for scouts; a
/// cheap-tier autonomous fork editing or deleting others' skills is too risky.
/// Persistent agents (`is_ephemeral == false`) are never denied here.
pub fn ephemeral_tool_denied(name: &str, is_ephemeral: bool, is_skill_scout: bool) -> bool {
    if !is_ephemeral || !is_ephemeral_disabled(name) {
        return false;
    }
    !(is_skill_scout && name == "create_skill")
}

/// Route a tool call to its handler. Tries builtins first; if the name isn't
/// recognized, falls back to HTTP integrations attached to the agent via
/// `agent_integrations`.
pub async fn execute_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    if ephemeral_tool_denied(name, ctx.ephemeral_parent_id.is_some(), ctx.is_skill_scout) {
        return ToolResult::Error(format!(
            "Tool '{}' is unavailable to ephemeral forks. You're a one-turn responder, not a state-changer — answer your callback via send_message and finish your turn. Read-only tools (read_file, bash, web_search, ask_agent, search_agents, etc.) remain available.",
            name
        ));
    }
    match name {
        "spawn_agent" => spawn_agent::exec(ctx, args).await,
        "send_message" => send_message::exec(ctx, args).await,
        "search_agents" => search_agents::exec(ctx, args).await,
        "ask_user" => ask_user::exec(ctx, args).await,
        "ask_agent" => ask_agent::exec(ctx, args).await,
        "list_pending_callbacks" => list_pending_callbacks::exec(ctx, args).await,
        "enter_workstream" => workstream::exec_enter(ctx, args).await,
        "exit_workstream" => workstream::exec_exit(ctx, args).await,
        "invite_to_workstream" => workstream::exec_invite(ctx, args).await,
        "bash" => bash::exec(ctx, args).await,
        "read_file" => read_file::exec(ctx, args).await,
        "read_upload" => read_upload::exec(ctx, args).await,
        "edit_file" => edit_file::exec(ctx, args).await,
        "write_file" => write_file::exec(ctx, args).await,
        "search_web" => web_search::exec(ctx, args).await,
        "search_integrations" => search_integrations::exec(ctx, args).await,
        "attach_integration" => attach_integration::exec(ctx, args).await,
        "create_http_integration" => create_http_integration::exec(ctx, args).await,
        "list_http_integrations" => list_http_integrations::exec(ctx, args).await,
        "update_http_integration" => update_http_integration::exec(ctx, args).await,
        "delete_http_integration" => delete_http_integration::exec(ctx, args).await,
        "create_inbound_webhook" => create_inbound_webhook::exec(ctx, args).await,
        "create_mcp_integration" => create_mcp_integration::exec(ctx, args).await,
        "create_schedule" => create_schedule::exec(ctx, args).await,
        "list_schedules" => list_schedules::exec(ctx, args).await,
        "update_schedule" => update_schedule::exec(ctx, args).await,
        "delete_schedule" => delete_schedule::exec(ctx, args).await,
        "create_watcher" => create_watcher::exec(ctx, args).await,
        "list_watchers" => list_watchers::exec(ctx, args).await,
        "update_watcher" => update_watcher::exec(ctx, args).await,
        "delete_watcher" => delete_watcher::exec(ctx, args).await,
        "list_common_integrations" => list_common_integrations::exec(ctx, args).await,
        "install_common_integration" => install_common_integration::exec(ctx, args).await,
        "uninstall_common_integration" => uninstall_common_integration::exec(ctx, args).await,
        "get_timezone" => get_timezone::exec(ctx, args).await,
        "use_skill" => use_skill::exec(ctx, args).await,
        "browse_skills" => browse_skills::exec(ctx, args).await,
        "read_skill" => read_skill::exec(ctx, args).await,
        "create_skill" => create_skill::exec(ctx, args).await,
        "update_skill" => update_skill::exec(ctx, args).await,
        "delete_skill" => delete_skill::exec(ctx, args).await,
        _ => {
            // MCP tool dispatch — `mcp_{integration_name}_{tool_name}` was
            // injected into the per-turn tool list by the executor; the
            // namespace map has the (integration_id, original_tool_name)
            // pair.
            if let Some((int_id, original_name)) = ctx.mcp_namespace_map.get(name) {
                let arguments = match args {
                    Value::Object(map) => Some(map.clone()),
                    Value::Null => None,
                    _ => {
                        return ToolResult::Error(format!(
                            "MCP tool '{}' arguments must be a JSON object, got {}",
                            name,
                            match args {
                                Value::Array(_) => "array",
                                Value::String(_) => "string",
                                Value::Number(_) => "number",
                                Value::Bool(_) => "bool",
                                _ => "other",
                            }
                        ));
                    }
                };
                return match ctx.mcp.call_tool(int_id, original_name, arguments).await {
                    Ok(result) => {
                        // In-band tool error: server-side validation / business
                        // logic failed. Surface as ToolResult::Error so the
                        // agent's history shows it, not as a Success blob.
                        if matches!(result.is_error, Some(true)) {
                            let text = serde_json::to_string(&result.content)
                                .unwrap_or_else(|_| "<unserializable error content>".into());
                            ToolResult::Error(format!("MCP tool reported error: {}", text))
                        } else {
                            // Success: serialize the result. Future work
                            // could surface binary content blocks via
                            // SuccessWithBinary, but text-only is the common
                            // case for the headline servers (Slack/Telegram/
                            // GitHub-MCP).
                            match serde_json::to_value(&result) {
                                Ok(v) => ToolResult::Success(v),
                                Err(e) => ToolResult::Error(format!(
                                    "MCP tool returned ok but result didn't serialize: {}",
                                    e
                                )),
                            }
                        }
                    }
                    Err(e) => ToolResult::Error(format!(
                        "MCP call failed (transport / server error): {}. The integration may have \
                         crashed or never connected; check its status and recreate if needed.",
                        e
                    )),
                };
            }
            // Check injected integrations for matching tool_name (HTTP path).
            if let Some(node) = ctx
                .injected_integrations
                .iter()
                .find(|n| n.config.get("tool_name").and_then(|v| v.as_str()) == Some(name))
            {
                http_integration::exec(node, args, ctx.pool, ctx.credential_key).await
            } else {
                ToolResult::Error(format!("Unknown tool: {}", name))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_ephemeral_disabled;

    // Lock the gated list. Adding a state-mutating tool means adding it to
    // is_ephemeral_disabled in the same diff — otherwise an ephemeral fork
    // could call it, violating the "answer-only, no canvas state changes"
    // contract.

    #[test]
    fn gated_tools_are_disabled() {
        for name in [
            "write_file",
            "edit_file",
            "ask_user",
            "enter_workstream",
            "exit_workstream",
            "invite_to_workstream",
            "attach_integration",
            "create_http_integration",
            "update_http_integration",
            "delete_http_integration",
            "list_http_integrations",
            "create_inbound_webhook",
            "create_mcp_integration",
            "list_common_integrations",
            "install_common_integration",
            "uninstall_common_integration",
            "create_schedule",
            "update_schedule",
            "delete_schedule",
            "list_schedules",
            "create_watcher",
            "update_watcher",
            "delete_watcher",
            "list_watchers",
            "use_skill",
            "create_skill",
            "update_skill",
            "delete_skill",
        ] {
            assert!(
                is_ephemeral_disabled(name),
                "{name} must be gated for ephemeral forks"
            );
        }
    }

    #[test]
    fn read_and_messaging_tools_are_allowed() {
        // Tools forks DO need: send the callback response, ask other agents,
        // spawn helpers (forced ephemeral by spawn_agent), read state and
        // poke the filesystem in read-only ways.
        for name in [
            "send_message",
            "ask_agent",
            "spawn_agent",
            "bash",
            "read_file",
            "read_upload",
            "search_web",
            "list_pending_callbacks",
            "search_agents",
            "search_integrations",
            "get_timezone",
        ] {
            assert!(
                !is_ephemeral_disabled(name),
                "{name} must be available to ephemeral forks"
            );
        }
    }

    #[test]
    fn skill_scout_carve_out_is_create_only() {
        use super::ephemeral_tool_denied;
        // A skill-scout fork may create_skill — its whole job.
        assert!(!ephemeral_tool_denied("create_skill", true, true));
        // ...but NOT update/delete others' skills, nor any other mutation.
        assert!(ephemeral_tool_denied("update_skill", true, true));
        assert!(ephemeral_tool_denied("delete_skill", true, true));
        assert!(ephemeral_tool_denied("write_file", true, true));
        // A non-scout fork is still denied create_skill.
        assert!(ephemeral_tool_denied("create_skill", true, false));
        // Persistent agents (not ephemeral) are never denied by this gate,
        // scout flag notwithstanding.
        assert!(!ephemeral_tool_denied("create_skill", false, false));
        assert!(!ephemeral_tool_denied("write_file", false, false));
        // Read-only tools are fine for any fork.
        assert!(!ephemeral_tool_denied("read_file", true, true));
        assert!(!ephemeral_tool_denied("read_file", true, false));
    }

    #[test]
    fn unknown_tool_name_is_not_disabled() {
        // The gate is a deny-list, not an allow-list. Unknown tool names
        // (e.g., MCP-injected `mcp_*` tools or HTTP integration tools)
        // pass through the gate unchanged and dispatch to their handler.
        assert!(!is_ephemeral_disabled("mcp_github_create_issue"));
        assert!(!is_ephemeral_disabled("slack_send_message"));
        assert!(!is_ephemeral_disabled(""));
    }
}
