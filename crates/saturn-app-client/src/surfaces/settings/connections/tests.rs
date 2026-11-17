use super::*;
fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}
#[test]
fn configured_deployment_search_key_is_not_removable_or_called_verified() {
    let html = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true,
            search: vec![SearchProviderView { id: "tavily".into(), configured: true, removable: false, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(html.contains("Deployment-supplied key configured; cannot remove here"));
    assert!(!html.contains("Remove stored search key…"));
    assert!(html.contains("type=\"password\""));
    assert!(!html.contains("value=\"off\""));
    assert!(!html.contains("Fallback"));
}
#[test]
fn invalid_organization_cannot_navigate_and_valid_setup_preserves_current_tab_drafts() {
    let invalid = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, org: "invalid/name".into(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!invalid.contains("href=\"/api/v1/auth/github/app/new"));
    let valid = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, org: "synthetic-org".into(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(valid.contains("href=\"/api/v1/auth/github/app/new?owner=synthetic-org\""));
    assert!(valid.contains("target=\"_blank\""));
    assert!(valid.contains("noopener noreferrer"));
}
#[test]
fn empty_selected_pool_has_disabled_apply_and_separate_explicit_all_action() {
    let html = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { pool_loaded: true, pool_status: FormStatus { dirty: true, ..Default::default() }, ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(html.contains("Use all installed repositories…"));
    let before_apply = html.split("Apply repository pool").next().unwrap();
    assert!(before_apply
        .rsplit("<button")
        .next()
        .unwrap()
        .contains("disabled"));
    assert!(!html.contains("Uninstall installation from GitHub…"));
    assert!(!html.contains("Forget local App registration…"));
}
#[test]
fn host_grant_shows_actual_scope_and_revoke_is_agent_local() {
    let html = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, hosts: vec![HostGrantView { target: "host:a:3:nas".into(), agent_id: "a".into(), agent_label: "Synthetic agent".into(), host: "nas".into(), addresses: vec!["192.168.1.2".into()], granted: "Synthetic date".into(), ..Default::default() }], ..Default::default() }, on_intent: |_| {}, initial: "host:host:a:3:nas".to_string() } },
    );
    assert!(html.contains("192.168.1.2"));
    assert!(html.contains("Synthetic agent"));
    assert!(html.contains("other agents are unchanged"));
    assert!(html.contains("Revoke agent") && html.contains("host access…"));
}
#[test]
fn connections_are_one_list_row_each_and_first_row_is_inspected() {
    let html = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true,
            search: vec![SearchProviderView { id: "tavily".into(), configured: true, removable: true, ..Default::default() },
                SearchProviderView { id: "exa".into(), ..Default::default() }],
            selected_search: Some("tavily".into()),
            hosts: vec![HostGrantView { target: "host:a:3:nas".into(), host: "nas".into(), agent_label: "Synthetic agent".into(), ..Default::default() }],
            ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert_eq!(
        html.matches("class=\"settings-split-row\"").count(),
        4,
        "tavily, exa, GitHub, host"
    );
    assert!(html.contains("Web search · Stored key · Active"));
    assert!(html.contains("Web search · Not configured"));
    // First row auto-selected: only its inspector is shown.
    assert_eq!(html.matches("aria-selected=\"true\"").count(), 1);
    assert!(
        html.contains("id=\"settings-connections-list-row-search:tavily\" aria-selected=\"true\"")
            || html.contains(
                "aria-selected=\"true\" id=\"settings-connections-list-row-search:tavily\""
            )
    );
    assert!(html.contains("Remove stored search key…"));
    assert!(!html.contains("Validate and apply PAT"));
    assert!(html.contains("Refresh connections"));
    assert!(html.contains("Search connections"));
}
#[test]
fn github_inspector_keeps_every_github_control() {
    let html = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { configured: true, can_disconnect: true, can_forget: true, pool_loaded: true, ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    for label in [
        "Active GitHub source",
        "Refresh GitHub status",
        "Validate and apply PAT",
        "Remove stored PAT…",
        "Uninstall installation from GitHub…",
        "Forget local App registration…",
        "Load installed repositories",
        "Apply repository pool",
    ] {
        assert!(html.contains(label), "{label}");
    }
    assert!(
        html.contains("No active grants"),
        "empty hosts still listed"
    );
}
#[test]
fn github_connect_links_are_offered_only_on_the_default_canvas() {
    let html = crate::canvas::with_prefix("/c/abc", || {
        render(
            || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, can_install: true, org: "synthetic-org".into(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
        )
    });
    assert!(!html.contains("/auth/github/"));
    assert!(html.contains("Connect GitHub from the default canvas"));
}
