use super::*;
fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}
#[test]
fn configured_key_is_write_only_not_reported_as_verified() {
    let html = render(|| {
        rsx! { ModelsProvidersView { data: ModelsProvidersData {
            loaded: true, builtins: vec![ProviderRow { id: "groq".into(), label: "Groq".into(), configured: true, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(html.contains("type=\"password\""));
    assert!(html.contains("Key configured · not connection-tested"));
    assert!(!html.contains(">Verified<"));
    assert!(!html.contains("Refresh models"));
    assert!(html.contains("Remove stored key…"));
}
#[test]
fn fixed_effort_catalog_includes_off_xhigh_and_max_without_new_tier_controls() {
    let html = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, ..Default::default() }, on_intent: |_| {} } },
    );
    for effort in ["off", "low", "medium", "high", "xhigh", "max"] {
        assert!(html.contains(&format!("value=\"{effort}\"")));
    }
    assert!(!html.contains("Rename tier"));
    assert!(!html.contains("Add tier"));
    assert!(!html.contains("Fallback"));
}
#[test]
fn optional_codex_route_absence_hides_signin_while_available_status_retains_expiry() {
    let absent = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, chosen: "codex".into(), ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!absent.contains("Start / reconnect sign-in"));
    let expired = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, chosen: "codex".into(), codex: CodexView { available: true, needs_relogin: true, ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(expired.contains("Sign-in expired; reconnect required."));
    assert!(expired.contains("Start / reconnect sign-in"));
}
#[test]
fn pending_context_retains_controlled_sibling_fields_and_disables_mutations() {
    let html = render(|| {
        rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true,
            contexts: vec![ContextRow { key: "openai::synthetic".into(), label: "Synthetic".into(), max_tokens: "8000".into(), compact_threshold: "6000".into(), retain_percent: "30".into(), has_override: true,
                status: FormStatus { pending: true, dirty: true, ..Default::default() }, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(html.contains("value=\"8000\""));
    assert!(html.contains("value=\"6000\""));
    assert!(html.contains("value=\"30\""));
    assert!(html.contains("aria-busy=\"true\""));
    assert!(html.contains("Working…"));
}

#[test]
fn claude_absent_route_is_hidden_and_expired_account_is_honestly_labelled() {
    let absent = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, chosen: "claude".into(), ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!absent.contains("Claude"));
    assert!(!absent.contains("Connect / reconnect Claude"));
    let expired = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, chosen: "claude".into(), claude: ClaudeView { available: true, connected: true, needs_relogin: true, pending_login: true, ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    for copy in [
        "Claude",
        "No API-key fallback",
        "Authorization code#state",
        "not paste a callback URL",
        "Sign-in expired; reconnect required.",
    ] {
        assert!(expired.contains(copy), "missing {copy}");
    }
    assert!(expired.contains("type=\"password\""));
    let refresh = expired
        .split("Refresh Claude models")
        .next()
        .unwrap()
        .rsplit("<button")
        .next()
        .unwrap();
    assert!(
        refresh.contains("disabled"),
        "expired account must not refresh: {refresh}"
    );
    assert!(!expired.contains("localhost:"));
}
