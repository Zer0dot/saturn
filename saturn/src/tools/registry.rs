//! The LLM-visible tool surface: tool definitions, built-in name list, and
//! the ephemeral-fork gating predicates.

use genai::chat::Tool;

use super::{
    ask_agent, ask_user, attach_integration, bash, browse_skills, create_http_integration,
    create_inbound_webhook, create_mcp_integration, create_schedule, create_skill, create_watcher,
    delete_http_integration, delete_schedule, delete_skill, delete_watcher, edit_file,
    get_timezone, install_common_integration, list_common_integrations, list_http_integrations,
    list_pending_callbacks, list_schedules, list_watchers, read_file, read_skill, read_upload,
    request_github_repo, search_agents, search_integrations, send_message, spawn_agent,
    uninstall_common_integration, update_http_integration, update_schedule, update_skill,
    update_watcher, use_skill, web_search, workstream, write_file,
};

/// Get all tool definitions for the LLM.
pub fn get_tool_definitions() -> Vec<Tool> {
    vec![
        spawn_agent::tool(),
        send_message::tool(),
        search_agents::tool(),
        ask_user::tool(),
        ask_agent::tool(),
        list_pending_callbacks::tool(),
        request_github_repo::tool(),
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
        "request_github_repo",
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
            // Creates an approval obligation a one-turn fork would never see
            // answered; the persistent agent requests grants.
            | "request_github_repo"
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
            "request_github_repo",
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
