//! Tool-call dispatch: routes a named tool call to its handler, plus the
//! name-validation machinery and per-path file locks that dispatch relies on.

use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Mutex as AsyncMutex;

use super::registry::{builtin_tool_names, ephemeral_tool_denied};
use super::{
    ask_agent, ask_user, attach_integration, attach_skill, bash, browse_skills,
    create_http_integration, create_inbound_webhook, create_mcp_integration,
    create_remote_mcp_integration, create_schedule, create_skill, create_watcher,
    defer_callback_reminders, delete_http_integration, delete_schedule, delete_skill,
    delete_watcher, detach_skill, edit_file, fork_skill, get_timezone, http_integration,
    install_common_integration, list_common_integrations, list_http_integrations,
    list_pending_callbacks, list_schedules, list_watchers, read_file, read_skill, read_upload,
    request_github_repo, request_private_host, search_agents, search_integrations, send_message,
    show_integrations, spawn_agent, uninstall_common_integration, update_http_integration,
    update_schedule, update_skill, update_watcher, use_skill, web_search, workstream, write_file,
    ToolContext, ToolResult,
};

type FileLocks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;
static FILE_LOCKS: OnceLock<FileLocks> = OnceLock::new();

/// Validates tool_name format; rejects `mcp_` prefix — reserved for MCP
/// dispatch (`mcp_<name>_<tool>`) to avoid colliding with `execute_tool`.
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

/// Validates tool_name: format + built-in + per-agent collision checks.
/// Shared by REST POST and create_http_integration — must stay in lockstep
/// or one path can mint a duplicate tool_name the other rejects.
pub async fn validate_http_integration_tool_name(
    pool: &SqlitePool,
    agent_id: &str,
    tool_name: &str,
) -> Result<(), String> {
    validate_tool_name(tool_name)?;
    if builtin_tool_names().contains(&tool_name) {
        return Err(format!(
            "Tool name '{}' collides with a built-in tool",
            tool_name
        ));
    }
    // Duplicate tool_name here would silently shadow entries in dispatch table.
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

/// Get or create a per-path async mutex serializing file writes. Sweeps
/// unreferenced entries every 64 map insertions to bound growth.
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

/// A whole-args payload that arrived as a JSON-encoded string (some
/// OpenAI-compat models double-encode; genai's resilient parse forwards it
/// verbatim): re-parse when it yields an object — top-level args must be an
/// object, so this can never misread a legitimate string value.
pub fn repair_stringified_args(args: &Value) -> Option<Value> {
    let s = args.as_str()?;
    let parsed: Value = serde_json::from_str(s).ok()?;
    parsed.is_object().then_some(parsed)
}

#[derive(Default)]
pub(crate) struct ToolActivity {
    pub shown_integrations: Vec<String>,
    pub awaiting_authorization: Vec<String>,
}

#[derive(Default)]
pub(crate) enum DispatchState {
    #[default]
    NotStarted,
    Unknown,
    Shell(std::sync::Arc<super::shell_sessions::Session>),
}

#[derive(Default)]
pub(crate) struct Receipt<'a> {
    pub call_id: &'a str,
    pub state: DispatchState,
}

/// Route built-in or attached tools without a chat activity sink.
pub async fn execute_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    execute_tool_with_activity(ctx, name, args, None, None, &mut Receipt::default()).await
}

pub(crate) async fn execute_tool_with_activity(
    ctx: &ToolContext<'_>,
    name: &str,
    args: &Value,
    activity: Option<&mut ToolActivity>,
    effect: Option<&http_integration::EffectPin>,
    receipt: &mut Receipt<'_>,
) -> ToolResult {
    let repaired = repair_stringified_args(args);
    let args = repaired.as_ref().unwrap_or(args);
    if ephemeral_tool_denied(name, ctx.ephemeral_parent_id.is_some(), ctx.is_skill_scout)
        && !super::tool_package::is_curation(name)
    {
        return ToolResult::Error(format!(
            "Tool '{}' is unavailable to ephemeral forks. You're a one-turn responder, not a state-changer — write your answer as your reply and end your turn; it goes back to whoever asked. Read-only tools (read_file, bash, web_search, ask_agent, search_agents, etc.) remain available.",
            name
        ));
    }
    if effect.is_some()
        && (builtin_tool_names().contains(&name) || ctx.mcp_namespace_map.contains_key(name))
    {
        return ToolResult::Error("integration_target_changed".into());
    }
    match name {
        "spawn_agent" => spawn_agent::exec(ctx, args).await,
        "send_message" => send_message::exec(ctx, args).await,
        "search_agents" => search_agents::exec(ctx, args).await,
        "ask_user" => ask_user::exec(ctx, args).await,
        "request_tool_approval" => {
            ToolResult::Error("Tool approval requires the active turn's blocked call".into())
        }
        "ask_agent" => ask_agent::exec(ctx, args).await,
        "list_pending_callbacks" => list_pending_callbacks::exec(ctx, args).await,
        "defer_callback_reminders" => defer_callback_reminders::exec(ctx, args).await,
        "request_github_repo" => request_github_repo::exec(ctx, args).await,
        "request_private_host" => request_private_host::exec(ctx, args).await,
        "enter_workstream" => workstream::exec_enter(ctx, args).await,
        "exit_workstream" => workstream::exec_exit(ctx, args).await,
        "invite_to_workstream" => workstream::exec_invite(ctx, args).await,
        "bash" => bash::exec(ctx, args, receipt).await,
        "shell_read" | "shell_write" | "shell_kill" | "shell_list" => {
            super::shell::exec(ctx, name, args).await
        }
        "publish_app" => super::publish_app::exec(ctx, args).await,
        "publish_scene" => super::publish_scene::exec(ctx, args).await,
        "processes" => super::processes::exec(ctx, args).await,
        "read_file" => read_file::exec(ctx, args).await,
        "search_files" => super::search_files::exec(ctx, args).await,
        "read_upload" => read_upload::exec(ctx, args).await,
        "edit_file" => edit_file::exec(ctx, args).await,
        "write_file" => write_file::exec(ctx, args).await,
        #[cfg(target_os = "linux")]
        "recursive_remove"
            if ctx.workspace_dir.is_some()
                && ctx.shared_dir.is_some()
                && super::recursive_remove_available() =>
        {
            super::recursive_remove::exec(ctx, args).await
        }
        "recursive_remove" => ToolResult::Error("Private workspace cleanup unavailable".into()),
        "search_web" => web_search::exec(ctx, args).await,
        "search_integrations" => search_integrations::exec(ctx, args).await,
        "show_integrations" => {
            let Some(activity) = activity else {
                return ToolResult::Error("This tool needs a chat to show integrations".into());
            };
            show_integrations::exec(ctx, args, &mut activity.shown_integrations).await
        }
        "attach_integration" => attach_integration::exec(ctx, args).await,
        "create_http_integration" => create_http_integration::exec(ctx, args).await,
        "list_http_integrations" => list_http_integrations::exec(ctx, args).await,
        "update_http_integration" => update_http_integration::exec(ctx, args).await,
        "delete_http_integration" => delete_http_integration::exec(ctx, args).await,
        "create_inbound_webhook" => create_inbound_webhook::exec(ctx, args).await,
        "create_mcp_integration" => create_mcp_integration::exec(ctx, args).await,
        "create_remote_mcp_integration" => {
            create_remote_mcp_integration::exec(ctx, args, activity).await
        }
        "create_schedule" => create_schedule::exec(ctx, args).await,
        "list_schedules" => list_schedules::exec(ctx, args).await,
        "update_schedule" => update_schedule::exec(ctx, args).await,
        "delete_schedule" => delete_schedule::exec(ctx, args).await,
        "create_watcher" => create_watcher::exec(ctx, args).await,
        "list_watchers" => list_watchers::exec(ctx, args).await,
        "update_watcher" => update_watcher::exec(ctx, args).await,
        "delete_watcher" => delete_watcher::exec(ctx, args).await,
        "list_common_integrations" => list_common_integrations::exec(ctx, args).await,
        "install_common_integration" => install_common_integration::exec(ctx, args, activity).await,
        "uninstall_common_integration" => uninstall_common_integration::exec(ctx, args).await,
        "get_timezone" => get_timezone::exec(ctx, args).await,
        "use_skill" => use_skill::exec(ctx, args).await,
        "browse_skills" => browse_skills::exec(ctx, args).await,
        "read_skill" => read_skill::exec(ctx, args).await,
        "create_skill" => create_skill::exec(ctx, args).await,
        "fork_skill" => fork_skill::exec(ctx, args).await,
        "update_skill" => update_skill::exec(ctx, args).await,
        "delete_skill" => delete_skill::exec(ctx, args).await,
        "attach_skill" => attach_skill::exec(ctx, args).await,
        "detach_skill" => detach_skill::exec(ctx, args).await,
        "recommend_skill" => super::recommend_skill::exec(ctx, args).await,
        "save_tool" | "browse_tools" | "use_tool" | "attach_tool" | "detach_tool" | "swap_tool"
        | "recommend_tool" => super::tool_package::exec(ctx, name, args).await,
        _ => {
            // MCP dispatch: `mcp_{integration}_{tool}` was injected per-turn;
            // namespace map holds (integration_id, original_name).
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
                let call = if activity.is_some() && ctx.ephemeral_parent_id.is_none() {
                    ctx.mcp
                        .call_tool_for_agent(int_id, original_name, arguments)
                        .await
                } else {
                    ctx.mcp.call_tool(int_id, original_name, arguments).await
                };
                return match call {
                    Ok(result) => {
                        // In-band tool error -> ToolResult::Error, not Success.
                        if matches!(result.is_error, Some(true)) {
                            let text = serde_json::to_string(&result.content)
                                .unwrap_or_else(|_| "<unserializable error content>".into());
                            ToolResult::Error(format!("MCP tool reported error: {}", text))
                        } else {
                            // Text-only; binary blocks not surfaced yet.
                            match serde_json::to_value(&result) {
                                Ok(v) => ToolResult::Success(v),
                                Err(e) => ToolResult::Error(format!(
                                    "MCP tool returned ok but result didn't serialize: {}",
                                    e
                                )),
                            }
                        }
                    }
                    Err(crate::mcp::McpError::NeedsAuthorization(msg)) => {
                        if let Some(activity) =
                            activity.filter(|_| ctx.ephemeral_parent_id.is_none())
                        {
                            activity.awaiting_authorization.push(int_id.clone());
                            ToolResult::Error("The integration needs authorization in chat. End your turn; Saturn will let you know when it connects.".into())
                        } else {
                            ToolResult::Error(msg)
                        }
                    }
                    Err(e) => ToolResult::Error(format!(
                        "MCP call failed (transport / server error): {}. The integration may have \
                         crashed or never connected; check its status and recreate if needed.",
                        e
                    )),
                };
            }
            if let Some(node) = ctx
                .injected_integrations
                .iter()
                .find(|n| n.config.get("tool_name").and_then(|v| v.as_str()) == Some(name))
            {
                // Host grants follow the integration: a fork runs the parent's
                // injected tools, so it must read the parent's approvals or an
                // inherited private-host integration dead-ends (the fork can't
                // call request_private_host — it's on the ephemeral denylist).
                http_integration::exec_in_context(ctx, node, args, effect).await
            } else {
                ToolResult::Error(format!("Unknown tool: {}", name))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::repair_stringified_args;
    use serde_json::json;

    #[test]
    fn repairs_only_a_string_that_parses_to_an_object() {
        // Whole args double-encoded by the model.
        let broken = json!("{\"questions\": [{\"question\": \"Which?\"}]}");
        let repaired = repair_stringified_args(&broken).expect("repaired");
        assert!(repaired["questions"].is_array());

        // A string parsing to a non-object must NOT be repaired: top-level
        // args are always an object, anything else is a genuine model error.
        assert!(repair_stringified_args(&json!("[1,2,3]")).is_none());
        assert!(repair_stringified_args(&json!("not json")).is_none());
        assert!(repair_stringified_args(&json!("42")).is_none());
        // Already-structured args pass through untouched.
        assert!(repair_stringified_args(&json!({"a": 1})).is_none());
        assert!(repair_stringified_args(&json!(null)).is_none());
    }
}
