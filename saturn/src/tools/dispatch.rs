//! Tool-call dispatch: routes a named tool call to its handler, plus the
//! name-validation machinery and per-path file locks that dispatch relies on.

use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Mutex as AsyncMutex;

use super::registry::{builtin_tool_names, ephemeral_tool_denied};
use super::{
    ask_agent, ask_user, attach_integration, bash, browse_skills, create_http_integration,
    create_inbound_webhook, create_mcp_integration, create_schedule, create_skill, create_watcher,
    delete_http_integration, delete_schedule, delete_skill, delete_watcher, edit_file,
    get_timezone, http_integration, install_common_integration, list_common_integrations,
    list_http_integrations, list_pending_callbacks, list_schedules, list_watchers, read_file,
    read_skill, read_upload, request_github_repo, search_agents, search_integrations, send_message,
    spawn_agent, uninstall_common_integration, update_http_integration, update_schedule,
    update_skill, update_watcher, use_skill, web_search, workstream, write_file, ToolContext,
    ToolResult,
};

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
    // Call through the parent re-export so `tools::validate_tool_name` stays
    // a live crate path for other tool-name-minting entry points.
    if let Err(msg) = super::validate_tool_name(tool_name) {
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
        "request_github_repo" => request_github_repo::exec(ctx, args).await,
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
