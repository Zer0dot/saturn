//! The builtin tool table: one row per tool with its definition, handler,
//! fork gating, approval tier and runtime flags.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use genai::chat::Tool;

use super::dispatch::{fail, finish, Call, Run};
use super::{
    ask_agent, ask_user, attach_integration, attach_skill, bash, browse_skills,
    create_http_integration, create_inbound_webhook, create_mcp_integration,
    create_remote_mcp_integration, create_schedule, create_skill, create_watcher,
    defer_callback_reminders, delete_http_integration, delete_schedule, delete_skill,
    delete_watcher, detach_skill, edit_file, fork_skill, get_timezone, install_common_integration,
    list_common_integrations, list_http_integrations, list_pending_callbacks, list_schedules,
    list_watchers, processes, publish_app, publish_scene, read_file, read_skill, read_upload,
    recommend_skill, request_github_repo, request_private_host, search_agents, search_files,
    search_integrations, send_message, shell, show_integrations, spawn_agent, tool_package,
    uninstall_common_integration, update_http_integration, update_schedule, update_skill,
    update_watcher, use_skill, web_search, workstream, write_file, ToolResult,
};
use crate::approval::rules::Tier;

/// Whether an ephemeral fork may call a tool. Gated tools stay advertised to
/// forks so the prompt-cache prefix is stable; dispatch refuses the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fork {
    Open,
    Denied,
    /// Denied except to a skill-scout fork (its curation set).
    Scout,
    /// The tool gates fork callers itself.
    SelfGated,
}

pub struct Spec {
    pub name: &'static str,
    def: fn() -> Tool,
    pub(super) run: Run,
    pub tier: Tier,
    pub fork: Fork,
    /// A call may change the agent's integrations, so the turn rebuilds its tools.
    pub mutates_integrations: bool,
    /// Runs without the caller's authorization snapshot.
    pub safe_without_authority: bool,
}

/// Rows read `name => handler, tier, modifiers…`. A bare module uses
/// `m::tool` and `m::exec(ctx, args)`; `[m]` uses `m::definitions()` and
/// `m::exec(ctx, name, args)`; `(def, run)` names both explicitly.
macro_rules! tools {
    (@def $name:literal $m:ident) => { $m::tool };
    (@def $name:literal [$m:ident]) => { || pick($m::definitions(), $name) };
    (@def $name:literal ($def:expr, $run:expr)) => { $def };
    (@run $m:ident) => { |c| finish($m::exec(c.ctx, c.args)) };
    (@run [$m:ident]) => { |c| finish($m::exec(c.ctx, c.name, c.args)) };
    (@run ($def:expr, $run:expr)) => { $run };
    (@set $s:ident no_forks) => { $s.fork = Fork::Denied };
    (@set $s:ident scout) => { $s.fork = Fork::Scout };
    (@set $s:ident self_gated) => { $s.fork = Fork::SelfGated };
    (@set $s:ident mutates) => { $s.mutates_integrations = true };
    (@set $s:ident without_authority) => { $s.safe_without_authority = true };
    ($($name:literal => $h:tt, $tier:ident $(, $modifier:ident)*;)*) => {
        &[$({
            #[allow(unused_mut)]
            let mut spec = Spec {
                name: $name,
                def: tools!(@def $name $h),
                run: tools!(@run $h),
                tier: Tier::$tier,
                fork: Fork::Open,
                mutates_integrations: false,
                safe_without_authority: false,
            };
            $(tools!(@set spec $modifier);)*
            spec
        }),*]
    };
}

/// Every builtin tool, in the order the model sees them.
static TOOLS: &[Spec] = tools! {
    "spawn_agent" => spawn_agent, Static;
    "send_message" => send_message, Static;
    "search_agents" => search_agents, Static, without_authority;
    "ask_user" => ask_user, Static, no_forks, without_authority;
    "request_tool_approval" => (
        request_tool_approval,
        |_| fail("Tool approval requires the active turn's blocked call")
    ), Static, no_forks;
    "ask_agent" => ask_agent, Static;
    // A fork answers with its output; its own ask isn't its to manage.
    "list_pending_callbacks" => list_pending_callbacks, Static, no_forks, without_authority;
    "defer_callback_reminders" => defer_callback_reminders, Static, no_forks;
    // Approval obligation a one-turn fork would never see answered.
    "request_github_repo" => request_github_repo, Static, no_forks;
    "request_private_host" => request_private_host, Static, no_forks;
    "enter_workstream" => (
        workstream::enter_tool,
        |c| finish(workstream::exec_enter(c.ctx, c.args))
    ), Static, no_forks;
    "exit_workstream" => (
        workstream::exit_tool,
        |c| finish(workstream::exec_exit(c.ctx, c.args))
    ), Static, no_forks;
    "invite_to_workstream" => (
        workstream::invite_tool,
        |c| finish(workstream::exec_invite(c.ctx, c.args))
    ), Static, no_forks;
    "bash" => (bash::tool, run_bash), Command;
    "publish_app" => publish_app, Command, no_forks;
    "publish_scene" => publish_scene, Static, no_forks;
    "processes" => processes, Static;
    "read_file" => read_file, File, without_authority;
    "search_files" => search_files, Static, without_authority;
    "read_upload" => read_upload, Static, without_authority;
    "edit_file" => edit_file, File, no_forks;
    "write_file" => write_file, File, no_forks;
    "search_web" => web_search, Static;
    "search_integrations" => search_integrations, Static, without_authority;
    "show_integrations" => (show_integrations::tool, run_show_integrations), Static, no_forks;
    "attach_integration" => attach_integration, Static, no_forks, mutates;
    "create_http_integration" => create_http_integration, HttpConfig, no_forks, mutates;
    "list_http_integrations" => list_http_integrations, Static, no_forks, without_authority;
    "update_http_integration" => update_http_integration, HttpConfig, no_forks, mutates;
    "delete_http_integration" => delete_http_integration, Static, no_forks, mutates;
    "create_inbound_webhook" => create_inbound_webhook, Static, no_forks, mutates;
    "create_mcp_integration" => create_mcp_integration, Command, no_forks, mutates;
    "create_remote_mcp_integration" => (create_remote_mcp_integration::tool, run_remote_mcp),
        HttpConfig, no_forks, mutates;
    "create_schedule" => create_schedule, Static, no_forks, mutates;
    "list_schedules" => list_schedules, Static, no_forks, without_authority;
    "update_schedule" => update_schedule, Static, no_forks, mutates;
    "delete_schedule" => delete_schedule, Static, no_forks, mutates;
    "create_watcher" => create_watcher, Command, no_forks;
    "list_watchers" => list_watchers, Static, no_forks, without_authority;
    "update_watcher" => update_watcher, Command, no_forks;
    "delete_watcher" => delete_watcher, Static, no_forks;
    "list_common_integrations" => list_common_integrations, Static, no_forks, without_authority;
    "install_common_integration" => (install_common_integration::tool, run_install_common),
        Command, no_forks, mutates;
    "uninstall_common_integration" => uninstall_common_integration, Static, no_forks, mutates;
    "get_timezone" => get_timezone, Static, without_authority;
    // No fork-of-fork (mirrors ask_agent); browse/read_skill stay available.
    "use_skill" => use_skill, Static, no_forks;
    "browse_skills" => browse_skills, Static, without_authority;
    "read_skill" => read_skill, Static, without_authority;
    "create_skill" => create_skill, Static, scout;
    "fork_skill" => fork_skill, Static, no_forks;
    "update_skill" => update_skill, Static, scout;
    "delete_skill" => delete_skill, Static, no_forks;
    "attach_skill" => attach_skill, Static, scout;
    "detach_skill" => detach_skill, Static, scout;
    "recommend_skill" => recommend_skill, Static, scout;
    "recursive_remove" => (recursive_remove_tool, run_recursive_remove), Static, no_forks;
    "shell_read" => [shell], Static, without_authority;
    "shell_write" => [shell], Command;
    "shell_kill" => [shell], Static;
    "shell_list" => [shell], Static, without_authority;
    "save_tool" => [tool_package], Call, self_gated;
    "browse_tools" => [tool_package], Static, without_authority;
    "use_tool" => [tool_package], Call;
    "attach_tool" => [tool_package], Static, self_gated;
    "detach_tool" => [tool_package], Static, self_gated;
    "swap_tool" => [tool_package], Static, self_gated;
    "recommend_tool" => [tool_package], Static, self_gated;
};

fn request_tool_approval() -> Tool {
    Tool::new("request_tool_approval")
        .with_description("Ask a human to allow one exact, eligible Auto Mode retry or deny it. Use the blocked-call ID or 'latest' (this turn). Returns the retried tool's result.")
        .with_schema(serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"blocked_call_id": {"type": "string"}},
            "required": ["blocked_call_id"]
        }))
}

fn pick(definitions: Vec<Tool>, name: &str) -> Tool {
    definitions
        .into_iter()
        .find(|tool| tool.name.as_str() == name)
        .expect("every grouped row has a definition")
}

fn run_bash<'a>(c: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    finish(bash::exec(c.ctx, c.args, c.receipt))
}

fn run_show_integrations<'a>(c: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    match c.activity {
        Some(activity) => finish(show_integrations::exec(
            c.ctx,
            c.args,
            &mut activity.shown_integrations,
        )),
        None => fail("This tool needs a chat to show integrations"),
    }
}

fn run_remote_mcp<'a>(c: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    finish(create_remote_mcp_integration::exec(
        c.ctx, c.args, c.activity,
    ))
}

fn run_install_common<'a>(c: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    finish(install_common_integration::exec(c.ctx, c.args, c.activity))
}

#[cfg(target_os = "linux")]
use super::recursive_remove::tool as recursive_remove_tool;

#[cfg(target_os = "linux")]
fn run_recursive_remove<'a>(c: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    let private = c.ctx.workspace_dir.is_some() && c.ctx.shared_dir.is_some();
    if private && super::recursive_remove_available() {
        finish(super::recursive_remove::exec(c.ctx, c.args))
    } else {
        fail("Private workspace cleanup unavailable")
    }
}

#[cfg(not(target_os = "linux"))]
fn recursive_remove_tool() -> Tool {
    unreachable!("recursive_remove is only advertised on Linux")
}

#[cfg(not(target_os = "linux"))]
fn run_recursive_remove<'a>(_: Call<'a, '_>) -> BoxFuture<'a, ToolResult> {
    fail("Private workspace cleanup unavailable")
}

fn definitions(recursive_remove: bool) -> Vec<Tool> {
    TOOLS
        .iter()
        .filter(|spec| recursive_remove || spec.name != "recursive_remove")
        .map(|spec| (spec.def)())
        .collect()
}

static DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| definitions(false));
static DEFINITIONS_WITH_REMOVE: LazyLock<Vec<Tool>> = LazyLock::new(|| definitions(true));
static NAMES: LazyLock<Vec<&str>> = LazyLock::new(|| TOOLS.iter().map(|s| s.name).collect());

/// Builtin definitions, built once. `recursive_remove` is included only for
/// an agent with private workspaces on a host that supports it.
pub fn builtin_definitions(private_workspace: bool) -> &'static [Tool] {
    if private_workspace && super::recursive_remove_available() {
        &DEFINITIONS_WITH_REMOVE
    } else {
        &DEFINITIONS
    }
}

/// Get all tool definitions for the LLM.
pub fn get_tool_definitions() -> Vec<Tool> {
    builtin_definitions(true).to_vec()
}

/// Built-in tool names for collision checking.
pub fn builtin_tool_names() -> &'static [&'static str] {
    &NAMES
}

pub fn spec(name: &str) -> Option<&'static Spec> {
    TOOLS.iter().find(|spec| spec.name == name)
}

/// True if `name` is a builtin gated for ephemeral forks, by dispatch
/// (`fork_refused`) or by the tool itself.
pub fn is_ephemeral_disabled(name: &str) -> bool {
    spec(name).is_some_and(|spec| spec.fork != Fork::Open)
}

/// The dispatch gate: whether `name` is refused to this caller. Unknown,
/// MCP and injected names always pass.
pub(crate) fn fork_refused(name: &str, is_fork: bool, is_scout: bool) -> bool {
    match spec(name).map(|spec| spec.fork) {
        Some(Fork::Denied) => is_fork,
        Some(Fork::Scout) => is_fork && !is_scout,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{fork_refused, is_ephemeral_disabled, Fork, Spec, TOOLS};
    use crate::approval::rules::{tier, Tier};
    use std::collections::BTreeSet;

    /// Builtins dispatch refuses to every ephemeral fork.
    const FORK_DENIED: [&str; 37] = [
        "ask_user",
        "attach_integration",
        "create_http_integration",
        "create_inbound_webhook",
        "create_mcp_integration",
        "create_remote_mcp_integration",
        "create_schedule",
        "create_watcher",
        "defer_callback_reminders",
        "delete_http_integration",
        "delete_schedule",
        "delete_skill",
        "delete_watcher",
        "edit_file",
        "enter_workstream",
        "exit_workstream",
        "fork_skill",
        "install_common_integration",
        "invite_to_workstream",
        "list_common_integrations",
        "list_http_integrations",
        "list_pending_callbacks",
        "list_schedules",
        "list_watchers",
        "publish_app",
        "publish_scene",
        "recursive_remove",
        "request_github_repo",
        "request_private_host",
        "request_tool_approval",
        "show_integrations",
        "uninstall_common_integration",
        "update_http_integration",
        "update_schedule",
        "update_watcher",
        "use_skill",
        "write_file",
    ];

    /// Builtins refused to forks except a skill scout (its curation set).
    const SCOUT_ONLY: [&str; 5] = [
        "attach_skill",
        "create_skill",
        "detach_skill",
        "recommend_skill",
        "update_skill",
    ];

    /// Names quoted between `start` and the next `end` in `source`.
    fn quoted(source: &'static str, start: &str, end: &str) -> BTreeSet<&'static str> {
        let body = &source[source.find(start).expect(start) + start.len()..];
        let body = &body[..body.find(end).expect(end)];
        body.split('"').skip(1).step_by(2).collect()
    }

    fn names_where(keep: impl Fn(&Spec) -> bool) -> BTreeSet<&'static str> {
        TOOLS.iter().filter(|s| keep(s)).map(|s| s.name).collect()
    }

    /// Pins each definition byte-for-byte, in model order (prompt-cache prefix).
    #[test]
    fn builtin_definitions_match_the_golden_file() {
        let golden: Vec<&str> = include_str!("builtin_definitions.jsonl").lines().collect();
        assert_eq!(golden.len(), TOOLS.len());
        for (spec, line) in TOOLS.iter().zip(&golden) {
            if spec.name != "recursive_remove" || cfg!(target_os = "linux") {
                let json = serde_json::to_string(&(spec.def)()).unwrap();
                assert_eq!(json, *line, "{} definition changed", spec.name);
            }
        }
        let advertised: Vec<&str> = TOOLS
            .iter()
            .zip(golden)
            .filter(|(spec, _)| spec.name != "recursive_remove")
            .map(|(_, line)| line)
            .collect();
        let json = serde_json::to_string(super::builtin_definitions(false)).unwrap();
        assert_eq!(json, format!("[{}]", advertised.join(",")));
    }

    #[test]
    fn every_row_defines_its_own_name_once() {
        assert_eq!(names_where(|_| true).len(), TOOLS.len());
        for spec in TOOLS {
            if spec.name != "recursive_remove" || cfg!(target_os = "linux") {
                assert_eq!((spec.def)().name.as_str(), spec.name);
            }
        }
        let defined: Vec<_> = super::get_tool_definitions()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        let mut listed = super::builtin_tool_names().to_vec();
        if !crate::tools::recursive_remove_available() {
            listed.retain(|name| *name != "recursive_remove");
        }
        assert_eq!(defined, listed);
    }

    #[test]
    fn every_row_has_a_named_tier() {
        for spec in TOOLS {
            assert_ne!(
                spec.tier,
                Tier::Unlisted,
                "{} has no approval tier",
                spec.name
            );
        }
    }

    #[test]
    fn table_agrees_with_approval_tiers() {
        for spec in TOOLS {
            assert_eq!(tier(spec.name), spec.tier, "{}", spec.name);
        }
    }

    #[test]
    fn table_agrees_with_integration_mutating_tools() {
        let listed = quoted(
            include_str!("../executor/streaming.rs"),
            "INTEGRATION_MUTATING_TOOLS: &[&str] = &[",
            "];",
        );
        assert_eq!(listed, names_where(|s| s.mutates_integrations));
    }

    #[test]
    fn table_agrees_with_safe_without_authority() {
        let listed = quoted(
            include_str!("../approval/mod.rs"),
            "fn safe_without_authority(tool: &str) -> bool {",
            "\n}",
        );
        assert_eq!(listed, names_where(|s| s.safe_without_authority));
    }

    #[test]
    fn self_gated_rows_are_the_catalog_curation_tools() {
        assert_eq!(
            names_where(|s| s.fork == Fork::SelfGated),
            names_where(|s| super::tool_package::is_curation(s.name))
        );
    }

    #[test]
    fn fork_gate_is_pinned() {
        let refused = |is_fork: bool, is_scout: bool| {
            names_where(|s| fork_refused(s.name, is_fork, is_scout))
        };
        let denied = BTreeSet::from(FORK_DENIED);
        assert_eq!(refused(true, false), &denied | &BTreeSet::from(SCOUT_ONLY));
        assert_eq!(refused(true, true), denied);
        assert!(refused(false, false).is_empty());
        assert!(refused(false, true).is_empty());
        let self_gated = names_where(|s| s.fork == Fork::SelfGated);
        assert_eq!(
            names_where(|s| is_ephemeral_disabled(s.name)),
            &refused(true, false) | &self_gated
        );
    }

    #[test]
    fn unknown_tool_name_is_not_disabled() {
        // Deny-list, not allow-list: unknown/MCP-injected names pass through.
        for name in ["mcp_github_create_issue", "slack_send_message", ""] {
            assert!(!is_ephemeral_disabled(name));
            assert!(!fork_refused(name, true, false));
        }
    }
}
