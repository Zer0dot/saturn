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
            builtins: vec![ProviderRow { id: "openai".into(), label: "OpenAI".into(), configured: true, ..Default::default() }],
            contexts: vec![ContextRow { key: "openai::synthetic".into(), label: "Synthetic".into(), provider: "openai".into(), max_tokens: "8000".into(), compact_threshold: "6000".into(), retain_percent: "30".into(), max_output_tokens: "16000".into(), has_override: true,
                status: FormStatus { pending: true, dirty: true, ..Default::default() }, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    // The unapplied draft opens its editor inside the provider's Models box.
    assert!(html.contains("data-override-open=\"true\""));
    assert!(html.contains("Overrides for Synthetic"));
    assert!(!html.contains("Model context overrides"));
    assert!(html.contains("value=\"8000\""));
    assert!(html.contains("value=\"6000\""));
    assert!(html.contains("value=\"30\""));
    assert!(html.contains("value=\"16000\""));
    assert!(html.contains("Max output tokens"));
    assert!(html.contains("aria-busy=\"true\""));
    assert!(html.contains("Working…"));
}

fn nested(selected: &str) -> ModelsProvidersData {
    let context = |key: &str, provider: &str, has_override: bool| ContextRow {
        key: key.into(),
        label: key.into(),
        provider: provider.into(),
        has_override,
        ..Default::default()
    };
    ModelsProvidersData {
        loaded: true,
        selected: selected.into(),
        codex: CodexView {
            available: true,
            connected: true,
            models: 1,
            ..Default::default()
        },
        claude: ClaudeView {
            available: true,
            connected: true,
            models: 1,
            ..Default::default()
        },
        contexts: vec![
            context("codex-model", "codex", true),
            context("claude-model", "claude", false),
            context("managed-model", "models-only:custom:m1", false),
        ],
        models_only: vec![ModelsOnlyRow {
            id: "models-only:custom:m1".into(),
            label: "Managed".into(),
            model_count: 1,
        }],
        ..Default::default()
    }
}
#[test]
fn subscription_and_models_only_rows_nest_only_their_own_overrides() {
    let codex =
        render(|| rsx! { ModelsProvidersView { data: nested("codex"), on_intent: |_| {} } });
    assert!(codex.contains("Models: open per-model overrides"));
    assert!(codex.contains("codex-model › Overrides · override set"));
    assert!(!codex.contains("claude-model › Overrides"));
    assert!(!codex.contains("managed-model › Overrides"));
    // Closed until picked: no editor, no draft, nothing to apply.
    assert!(codex.contains("data-override-open=\"false\""));
    assert!(!codex.contains("Apply context overrides"));
    let claude =
        render(|| rsx! { ModelsProvidersView { data: nested("claude"), on_intent: |_| {} } });
    assert!(claude.contains("claude-model › Overrides"));
    assert!(!claude.contains("codex-model › Overrides"));
    let managed = render(
        || rsx! { ModelsProvidersView { data: nested("models-only:custom:m1"), on_intent: |_| {} } },
    );
    assert!(managed.contains("Models only · 1 models"));
    assert!(managed.contains("managed-model › Overrides"));
    assert!(managed.contains("Read only"));
    for mutation in ["type=\"password\"", "Remove", "Disconnect", "Apply key"] {
        assert!(!managed.contains(mutation), "{mutation}");
    }
    // The standalone overrides inspector is gone; its id selects nothing.
    let orphan = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, selected: "contexts".into(), contexts: nested("").contexts, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!orphan.contains("Model context overrides"));
    assert!(!orphan.contains("Overrides"));
}
#[test]
fn override_editor_follows_the_rows_pick_else_its_first_draft_or_error() {
    let row = |key: &str, dirty: bool| ContextRow {
        key: key.into(),
        provider: "openai".into(),
        status: FormStatus {
            dirty,
            ..Default::default()
        },
        ..Default::default()
    };
    let contexts = vec![row("a", false), row("b", true), row("c", false)];
    let overrides = row_overrides(&contexts, "openai");
    assert_eq!(overrides.len(), 3);
    assert!(row_overrides(&contexts, "anthropic").is_empty());
    assert_eq!(
        open_override(None, "openai", &overrides).as_deref(),
        Some("b")
    );
    let pick = |row: &str, key: Option<&str>| (row.to_string(), key.map(String::from));
    assert_eq!(
        open_override(Some(&pick("openai", Some("c"))), "openai", &overrides).as_deref(),
        Some("c")
    );
    // Explicitly closed stays closed; a pick made on another row does not apply.
    assert_eq!(
        open_override(Some(&pick("openai", None)), "openai", &overrides),
        None
    );
    assert_eq!(
        open_override(Some(&pick("anthropic", Some("c"))), "openai", &overrides).as_deref(),
        Some("b")
    );
    assert_eq!(
        open_override(Some(&pick("openai", Some("gone"))), "openai", &overrides),
        None
    );
    assert_eq!(override_label(&overrides[1]), " › Overrides · unsaved");
}
#[test]
fn external_refresh_moves_the_button_out_and_keeps_it_through_load_and_error() {
    let inline = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { error: Some("Could not load".into()), ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(inline.contains("Refresh providers"));
    let hosted = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { error: Some("Could not load".into()), ..Default::default() }, external_refresh: true, on_intent: |_| {} } },
    );
    assert!(hosted.contains("Could not load"));
    assert!(!hosted.contains("Refresh providers"));
    let title = render(|| rsx! { RefreshProviders { on_intent: |_| {} } });
    assert!(title.contains("Refresh providers"));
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
