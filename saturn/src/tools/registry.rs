//! The LLM-visible tool surface: tool definitions, built-in name list, and
//! the ephemeral-fork gating predicates.

use genai::chat::Tool;

use super::{
    ask_agent, ask_user, attach_integration, attach_skill, bash, browse_skills,
    create_http_integration, create_inbound_webhook, create_mcp_integration,
    create_remote_mcp_integration, create_schedule, create_skill, create_watcher,
    defer_callback_reminders, delete_http_integration, delete_schedule, delete_skill,
    delete_watcher, detach_skill, edit_file, fork_skill, get_timezone, install_common_integration,
    list_common_integrations, list_http_integrations, list_pending_callbacks, list_schedules,
    list_watchers, publish_app, publish_scene, read_file, read_skill, read_upload,
    request_github_repo, request_private_host, search_agents, search_integrations, send_message,
    show_integrations, spawn_agent, uninstall_common_integration, update_http_integration,
    update_schedule, update_skill, update_watcher, use_skill, web_search, workstream, write_file,
};

/// Get all tool definitions for the LLM.
pub fn get_tool_definitions() -> Vec<Tool> {
    let mut tools = vec![
        spawn_agent::tool(),
        send_message::tool(),
        search_agents::tool(),
        ask_user::tool(),
        Tool::new("request_tool_approval")
            .with_description("Ask a human to allow one exact, eligible Auto Mode retry or deny it. Use the blocked-call ID or 'latest' (this turn). Returns the retried tool's result.")
            .with_schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {"blocked_call_id": {"type": "string"}},
                "required": ["blocked_call_id"]
            })),
        ask_agent::tool(),
        list_pending_callbacks::tool(),
        defer_callback_reminders::tool(),
        request_github_repo::tool(),
        request_private_host::tool(),
        workstream::enter_tool(),
        workstream::exit_tool(),
        workstream::invite_tool(),
        bash::tool(),
        publish_app::tool(),
        publish_scene::tool(),
        super::processes::tool(),
        read_file::tool(),
        super::search_files::tool(),
        read_upload::tool(),
        edit_file::tool(),
        write_file::tool(),
        web_search::tool(),
        search_integrations::tool(),
        show_integrations::tool(),
        attach_integration::tool(),
        create_http_integration::tool(),
        list_http_integrations::tool(),
        update_http_integration::tool(),
        delete_http_integration::tool(),
        create_inbound_webhook::tool(),
        create_mcp_integration::tool(),
        create_remote_mcp_integration::tool(),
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
        fork_skill::tool(),
        update_skill::tool(),
        delete_skill::tool(),
        attach_skill::tool(),
        detach_skill::tool(),
        super::recommend_skill::tool(),
    ];
    #[cfg(target_os = "linux")]
    if super::recursive_remove_available() {
        tools.push(super::recursive_remove::tool());
    }
    tools.extend(super::shell::definitions());
    tools.extend(super::tool_package::definitions());
    tools
}

/// Built-in tool names for collision checking.
pub fn builtin_tool_names() -> &'static [&'static str] {
    &[
        "spawn_agent",
        "send_message",
        "search_agents",
        "ask_user",
        "request_tool_approval",
        "ask_agent",
        "list_pending_callbacks",
        "defer_callback_reminders",
        "request_github_repo",
        "request_private_host",
        "enter_workstream",
        "exit_workstream",
        "invite_to_workstream",
        "bash",
        "shell_read",
        "shell_write",
        "shell_kill",
        "shell_list",
        "processes",
        "publish_app",
        "publish_scene",
        "read_file",
        "search_files",
        "read_upload",
        "edit_file",
        "write_file",
        "recursive_remove",
        "search_web",
        "search_integrations",
        "show_integrations",
        "attach_integration",
        "create_http_integration",
        "list_http_integrations",
        "update_http_integration",
        "delete_http_integration",
        "create_inbound_webhook",
        "create_mcp_integration",
        "create_remote_mcp_integration",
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
        "fork_skill",
        "update_skill",
        "delete_skill",
        "attach_skill",
        "detach_skill",
        "recommend_skill",
        "save_tool",
        "browse_tools",
        "use_tool",
        "attach_tool",
        "detach_tool",
        "swap_tool",
        "recommend_tool",
    ]
}

/// True if `name` is a builtin tool ephemeral forks must NOT execute (still
/// advertised, to keep the prompt-cache prefix stable — `execute_tool` is
/// the safety net). Gates state-mutating tools plus ask_user.
pub fn is_ephemeral_disabled(name: &str) -> bool {
    super::tool_package::is_curation(name)
        || matches!(
            name,
            "publish_app"
            | "publish_scene"
            | "write_file"
            | "recursive_remove"
            | "edit_file"
            | "ask_user"
            | "request_tool_approval"
            // A fork answers with its output; its own ask isn't its to manage.
            | "list_pending_callbacks"
            | "defer_callback_reminders"
            // Approval obligation a one-turn fork would never see answered.
            | "request_github_repo"
            | "request_private_host"
            | "enter_workstream"
            | "exit_workstream"
            | "invite_to_workstream"
            | "show_integrations"
            | "attach_integration"
            | "create_http_integration"
            | "update_http_integration"
            | "delete_http_integration"
            | "list_http_integrations"
            | "create_inbound_webhook"
            | "create_mcp_integration"
            | "create_remote_mcp_integration"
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
            // No fork-of-fork (mirrors ask_agent); browse/read_skill stay available.
            | "use_skill"
            | "create_skill"
            | "fork_skill"
            | "update_skill"
            | "delete_skill"
            | "attach_skill"
            | "detach_skill"
            | "recommend_skill"
        )
}

/// Whether `name` is denied given ephemeral status. Forks are denied gated
/// tools except a skill-scout fork's curation set (create/update/attach/
/// detach — never delete). Persistent agents are never denied here.
pub fn ephemeral_tool_denied(name: &str, is_ephemeral: bool, is_skill_scout: bool) -> bool {
    if !is_ephemeral || !is_ephemeral_disabled(name) {
        return false;
    }
    !(is_skill_scout
        && matches!(
            name,
            "create_skill" | "update_skill" | "attach_skill" | "detach_skill" | "recommend_skill"
        ))
}

#[cfg(test)]
mod tests {
    use super::is_ephemeral_disabled;

    #[test]
    fn builtin_names_match_tool_definitions() {
        let defined: std::collections::BTreeSet<String> = super::get_tool_definitions()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        let mut listed: std::collections::BTreeSet<String> = super::builtin_tool_names()
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(listed.len(), super::builtin_tool_names().len());
        if !crate::tools::recursive_remove_available() {
            assert!(listed.remove("recursive_remove"));
        }
        assert_eq!(defined, listed);
    }

    // Locks the gated list — new state-mutating tools must be added here too.

    #[test]
    fn gated_tools_are_disabled() {
        for name in [
            "write_file",
            "recursive_remove",
            "publish_app",
            "publish_scene",
            "edit_file",
            "ask_user",
            // A fork's own ask is settled by the executor, not chased by it.
            "list_pending_callbacks",
            "defer_callback_reminders",
            "request_github_repo",
            "request_private_host",
            "enter_workstream",
            "exit_workstream",
            "invite_to_workstream",
            "show_integrations",
            "attach_integration",
            "create_http_integration",
            "update_http_integration",
            "delete_http_integration",
            "list_http_integrations",
            "create_inbound_webhook",
            "create_mcp_integration",
            "create_remote_mcp_integration",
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
            "fork_skill",
            "update_skill",
            "delete_skill",
            "attach_skill",
            "detach_skill",
        ] {
            assert!(
                is_ephemeral_disabled(name),
                "{name} must be gated for ephemeral forks"
            );
        }
    }

    #[test]
    fn read_and_messaging_tools_are_allowed() {
        for name in [
            "send_message",
            "ask_agent",
            "spawn_agent",
            "bash",
            "read_file",
            "search_files",
            "read_upload",
            "search_web",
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
    fn skill_scout_carve_out_is_curation_only() {
        use super::ephemeral_tool_denied;
        // Curation set: create/update/attach/detach — never delete or use.
        assert!(!ephemeral_tool_denied("create_skill", true, true));
        assert!(!ephemeral_tool_denied("update_skill", true, true));
        assert!(!ephemeral_tool_denied("attach_skill", true, true));
        assert!(!ephemeral_tool_denied("detach_skill", true, true));
        assert!(ephemeral_tool_denied("delete_skill", true, true));
        assert!(ephemeral_tool_denied("fork_skill", true, true));
        assert!(ephemeral_tool_denied("use_skill", true, true));
        assert!(ephemeral_tool_denied("write_file", true, true));
        assert!(ephemeral_tool_denied("recursive_remove", true, true));
        // Non-scout forks get no carve-out at all.
        assert!(ephemeral_tool_denied("create_skill", true, false));
        assert!(ephemeral_tool_denied("update_skill", true, false));
        assert!(ephemeral_tool_denied("attach_skill", true, false));
        assert!(ephemeral_tool_denied("detach_skill", true, false));
        // Persistent agents are never denied, regardless of scout flag.
        assert!(!ephemeral_tool_denied("create_skill", false, false));
        assert!(!ephemeral_tool_denied("attach_skill", false, false));
        assert!(!ephemeral_tool_denied("write_file", false, false));
        assert!(!ephemeral_tool_denied("read_file", true, true));
        assert!(!ephemeral_tool_denied("read_file", true, false));
    }

    #[test]
    fn unknown_tool_name_is_not_disabled() {
        // Deny-list, not allow-list: unknown/MCP-injected names pass through.
        assert!(!is_ephemeral_disabled("mcp_github_create_issue"));
        assert!(!is_ephemeral_disabled("slack_send_message"));
        assert!(!is_ephemeral_disabled(""));
    }
}
