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
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, hosts: vec![HostGrantView { target: "host:a:3:nas".into(), agent_id: "a".into(), agent_label: "Synthetic agent".into(), host: "nas".into(), addresses: vec!["192.168.1.2".into()], granted: "Synthetic date".into(), ..Default::default() }], ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(html.contains("192.168.1.2"));
    assert!(html.contains("Synthetic agent"));
    assert!(html.contains("other agents are unchanged"));
    assert!(html.contains("Revoke agent") && html.contains("host access…"));
}
