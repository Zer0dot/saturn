use super::ladder::*;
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
fn effort_control_offers_only_the_selected_models_levels_and_no_tier_editing() {
    let html = render(|| {
        let mut ladder = ladder_fixture();
        ladder.rows[2].model.efforts = ["low", "medium", "high", "xhigh"]
            .map(String::from)
            .to_vec();
        ladder.rows[2].effort = Some("xhigh".into());
        rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, ladder, ..Default::default() }, on_intent: |_| {} } }
    });
    assert_eq!(html.matches("name=\"ladder-effort-powerful\"").count(), 4);
    assert_eq!(html.matches("name=\"ladder-effort-normal\"").count(), 5);
    assert!(html.contains("value=\"xhigh\" checked=true"));
    assert!(!html.contains("name=\"ladder-effort-cheap\""));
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
            contexts: vec![ContextRow { key: "openai::synthetic".into(), label: "Synthetic".into(), max_tokens: "8000".into(), compact_threshold: "6000".into(), retain_percent: "30".into(), max_output_tokens: "16000".into(), has_override: true,
                status: FormStatus { pending: true, dirty: true, ..Default::default() }, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(html.contains("value=\"8000\""));
    assert!(html.contains("value=\"6000\""));
    assert!(html.contains("value=\"30\""));
    assert!(html.contains("value=\"16000\""));
    assert!(html.contains("Max output tokens"));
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
fn ladder_fixture() -> LadderData {
    let levels = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let model = |id: &str, efforts: Vec<String>| LadderModel {
        id: id.into(),
        label: id.into(),
        group: "Anthropic".into(),
        cost: cost_rank(id),
        efforts,
        available: true,
    };
    let row = |tier: &str, m: LadderModel, effort: Option<&str>| LadderRow {
        tier: tier.into(),
        model: m,
        effort: effort.map(Into::into),
        ..Default::default()
    };
    let full = levels(&["off", "low", "medium", "high", "max"]);
    LadderData {
        rows: vec![
            row("cheap", model("retired-model", vec![]), None),
            row("normal", model("opus", full.clone()), Some("high")),
            row("powerful", model("sonnet", full.clone()), Some("max")),
        ],
        default_tier: "powerful".into(),
        models: vec![
            model("haiku", full.clone()),
            model("opus", full.clone()),
            model("sonnet", full),
        ],
        ..Default::default()
    }
}
#[test]
fn loaded_ladder_shows_stored_values_not_first_option() {
    // Regression on the ladder: each row renders its stored model,
    // effort and default — never the first option.
    let html = render(|| {
        rsx! { ModelsProvidersView { data: ModelsProvidersData {
            loaded: true, ladder: ladder_fixture(), ..Default::default()
        }, on_intent: |_| {} } }
    });
    for label in [
        "Cheap model: retired-model",
        "Normal model: opus",
        "Powerful model: sonnet",
    ] {
        assert!(html.contains(label), "{label}");
    }
    assert!(html.contains("value=\"high\" checked=true"), "{html}");
    assert!(html.contains("value=\"max\" checked=true"));
    assert!(html.contains("value=\"powerful\" checked=true"));
    assert!(!html.contains("value=\"off\" checked=true"));
    assert!(!html.contains("value=\"cheap\" checked=true"));
    assert!(html.contains("Not adjustable"));
    // Constant footprint: no notice text, Apply hidden with zero changes.
    assert!(!html.contains("unsaved change"));
    assert!(!html.contains(">Apply<"));
}
#[test]
fn ladder_with_changes_shows_apply_and_count() {
    let html = render(|| {
        let mut data = ladder_fixture();
        data.changes = 2;
        data.rows[1].effort_changed = true;
        rsx! { TierLadder { data, on_intent: |_| {} } }
    });
    assert!(html.contains("2 unsaved changes"));
    assert!(html.contains("Apply"));
    assert!(html.contains("Discard"));
}
#[test]
fn effort_rules() {
    let v = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let full = v(&["off", "low", "medium", "high", "max"]);
    assert_eq!(middle_effort(&full).as_deref(), Some("medium"));
    assert_eq!(middle_effort(&v(&["low", "high"])).as_deref(), Some("low"));
    assert_eq!(
        middle_effort(&v(&["off", "low", "high", "xhigh"])).as_deref(),
        Some("high")
    );
    assert_eq!(middle_effort(&[]), None);
    // identical sets keep level; different sets → middle.
    assert_eq!(
        effort_after_switch(&full, &full, Some("max")).as_deref(),
        Some("max")
    );
    assert_eq!(
        effort_after_switch(&full, &v(&["low", "medium", "high"]), Some("max")).as_deref(),
        Some("medium")
    );
    assert_eq!(
        effort_after_switch(&full, &v(&["low", "medium", "high"]), Some("low")).as_deref(),
        Some("medium")
    );
    assert_eq!(effort_after_switch(&full, &[], Some("low")), None);
    assert_eq!(effort_range(&full), "Off–Max");
    assert_eq!(effort_range(&[]), "No effort");
}
#[test]
fn unloaded_settings_show_loading_or_error_never_tier_values() {
    let loading = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData::default(), on_intent: |_| {} } },
    );
    assert!(loading.contains("Loading providers and model settings"));
    assert!(!loading.contains("Model tiers"));
    let failed = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { error: Some("Could not load".into()), ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(failed.contains("Could not load"));
    assert!(!failed.contains("Loading providers"));
    assert!(!failed.contains("Model tiers"));
}
