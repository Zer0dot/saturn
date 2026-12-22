use super::super::tests::render_root as render;
use super::ladder::*;
use super::*;
fn levels(levels: &[&str]) -> Vec<String> {
    levels.iter().map(|level| level.to_string()).collect()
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
fn custom_provider(pending: bool) -> ModelsProvidersData {
    ModelsProvidersData {
        loaded: true,
        selected: "custom:c1".into(),
        custom: vec![CustomProviderRow {
            id: "c1".into(),
            label: "Custom".into(),
            key: "sk-draft".into(),
            status: FormStatus {
                pending,
                ..Default::default()
            },
            ..Default::default()
        }],
        ..Default::default()
    }
}
#[test]
fn custom_provider_replacement_key_is_masked_and_locked_while_pending() {
    let key_input = |html: &str| {
        let input = html.split_once("<input id=\"custom-key-c1\"").unwrap().1;
        input.split_once('>').unwrap().0.to_string()
    };
    let idle =
        render(|| rsx! { ModelsProvidersView { data: custom_provider(false), on_intent: |_| {} } });
    let idle = key_input(&idle);
    assert!(idle.contains("type=\"password\""), "{idle}");
    assert!(!idle.contains("disabled"), "{idle}");
    let pending =
        render(|| rsx! { ModelsProvidersView { data: custom_provider(true), on_intent: |_| {} } });
    let pending = key_input(&pending);
    assert!(pending.contains("type=\"password\""), "{pending}");
    assert!(pending.contains("disabled"), "{pending}");
}
#[test]
fn effort_control_offers_only_the_selected_models_levels_and_no_tier_editing() {
    let html = render(|| {
        let mut ladder = ladder_fixture();
        ladder.rows[2].model.efforts = levels(&["low", "medium", "high", "xhigh"]);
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
            contexts: vec![ContextRow { key: "openai::synthetic".into(), model_id: "synthetic".into(), label: "Synthetic".into(), provider: "openai".into(), max_tokens: "8000".into(), compact_threshold: "6000".into(), retain_percent: "30".into(), max_output_tokens: "16000".into(), has_override: true,
                status: FormStatus { pending: true, dirty: true, ..Default::default() }, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(
        html.contains("aria-controls=\"model-overrides-openai::synthetic\""),
        "the unapplied draft opens its editor inside the provider's Models box"
    );
    assert!(html.contains("id=\"model-overrides-openai::synthetic\""));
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
        model_id: key.into(),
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
        contexts: vec![
            context("codex-model", "codex", true),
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
    assert!(codex.contains("aria-label=\"Overrides for codex-model\""));
    assert!(codex.contains("Override set"));
    assert!(!codex.contains("Overrides for managed-model"));
    assert!(!codex.contains("provider-model-check"));
    assert!(codex.contains("aria-expanded=\"false\""));
    assert!(!codex.contains("Apply overrides"));
    let managed = render(
        || rsx! { ModelsProvidersView { data: nested("models-only:custom:m1"), on_intent: |_| {} } },
    );
    assert!(managed.contains("Models only · 1 models"));
    assert!(managed.contains("Overrides for managed-model"));
    assert!(!managed.contains("Overrides for codex-model"));
    assert!(managed.contains("Read only"));
    for mutation in ["type=\"password\"", "Remove", "Disconnect", "Apply key"] {
        assert!(!managed.contains(mutation), "{mutation}");
    }
    let orphan = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { loaded: true, selected: "contexts".into(), contexts: nested("").contexts, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!orphan.contains("Model context overrides"));
    assert!(!orphan.contains("Overrides"));
}
#[test]
fn override_picks_preserve_each_providers_closed_state_and_draft() {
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
    assert_eq!(open_override(None, &overrides).as_deref(), Some("b"));
    let mut picks = OverridePicks::new();
    picks.insert("openai".into(), None);
    picks.insert("anthropic".into(), Some("other".into()));
    assert_eq!(open_override(picks.get("openai"), &overrides), None);
    picks.insert("openai".into(), Some("c".into()));
    assert_eq!(
        open_override(picks.get("openai"), &overrides).as_deref(),
        Some("c")
    );
    assert!(overrides[1].status.dirty);
}

#[test]
fn refresh_lives_with_the_host_title_and_load_errors_still_show() {
    let hosted = render(
        || rsx! { ModelsProvidersView { data: ModelsProvidersData { error: Some("Could not load".into()), ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(hosted.contains("Could not load"));
    assert!(!hosted.contains("Refresh providers"));
    let title = render(|| rsx! { RefreshProviders { on_intent: |_| {} } });
    assert!(title.contains("Refresh providers"));
}

#[test]
fn provider_catalog_offers_anthropic_keys_and_only_codex_sign_in() {
    let html = render(|| {
        let mut data = nested("codex");
        data.catalog.push(("anthropic".into(), "Anthropic".into()));
        rsx! { ModelsProvidersView { data, on_intent: |_| {} } }
    });
    let catalog = html
        .split_once("id=\"provider-catalog\"")
        .unwrap()
        .1
        .split_once("</select>")
        .unwrap()
        .0;
    let values: Vec<_> = catalog
        .split("value=\"")
        .skip(1)
        .map(|option| option.split_once('"').unwrap().0)
        .collect();
    assert_eq!(values, ["", "anthropic", "custom", "codex"]);
}

fn ladder_fixture() -> LadderData {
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
    assert!(
        !html.contains("unsaved change"),
        "no notice with zero changes"
    );
    assert!(!html.contains(">Apply<"), "Apply hidden with zero changes");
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
    let full = levels(&["off", "low", "medium", "high", "max"]);
    assert_eq!(middle_effort(&full).as_deref(), Some("medium"));
    assert_eq!(
        middle_effort(&levels(&["low", "high"])).as_deref(),
        Some("low")
    );
    assert_eq!(
        middle_effort(&levels(&["off", "low", "high", "xhigh"])).as_deref(),
        Some("high")
    );
    assert_eq!(middle_effort(&[]), None);
    assert_eq!(
        effort_after_switch(&full, &full, Some("max")).as_deref(),
        Some("max"),
        "identical effort sets keep the level"
    );
    assert_eq!(
        effort_after_switch(&full, &levels(&["low", "medium", "high"]), Some("max")).as_deref(),
        Some("medium"),
        "a different effort set falls back to its middle"
    );
    assert_eq!(
        effort_after_switch(&full, &levels(&["low", "medium", "high"]), Some("low")).as_deref(),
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
