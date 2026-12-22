//! Tier self-heal — provider-key and custom-provider mutations re-point any
//! tier stuck on an un-dispatchable model, so tier defaults always dispatch.

use crate::common::{
    drain, test_app_authed, test_app_with_config_and_state, test_app_with_events, Api,
};
use axum::http::StatusCode;
use saturn::events::SystemEvent;
use serde_json::json;

const PROVIDER_KEYS: &str = "/api/v1/provider-keys";
const TIER_MODELS: &str = "/api/v1/settings/tier-models";
const CUSTOM_PROVIDERS: &str = "/api/v1/custom-providers";
const CLAUDE: [&str; 3] = ["claude-haiku-4-5", "claude-sonnet-4-6", "claude-opus-4-8"];
const KIMI: [&str; 3] = ["kimi-k2.6", "kimi-k2.6", "kimi-k3"];
const COMPILE_DEFAULTS: [&str; 3] = ["claude-haiku-4-5", "kimi-k2.6", "claude-opus-4-8"];

async fn authed() -> Api {
    let (app, _pool, cookie) = test_app_authed().await;
    Api::new(&app, &cookie)
}

async fn set_key(api: &Api, provider: &str) {
    let body = json!({"provider": provider, "value": format!("sk-{provider}")});
    api.post(PROVIDER_KEYS, body)
        .await
        .is(StatusCode::NO_CONTENT);
}

async fn delete(api: &Api, uri: &str) {
    api.delete(uri).await.is(StatusCode::NO_CONTENT);
}

/// `[cheap, normal, powerful]` as `GET /settings/tier-models` reports them.
async fn tiers(api: &Api) -> [String; 3] {
    let body = api.get(TIER_MODELS).await.ok();
    ["cheap", "normal", "powerful"].map(|tier| body[tier].as_str().unwrap().to_string())
}

/// Create a custom provider (IP-literal https URL: SSRF-safe, no DNS).
async fn create_custom_provider(api: &Api, name: &str) -> String {
    let body = json!({
        "display_name": name,
        "base_url": "https://1.1.1.1/v1/",
        "api_key": "sk-custom",
    });
    let created = api.post(CUSTOM_PROVIDERS, body).await;
    created.is(StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn add_custom_model(
    api: &Api,
    provider_id: &str,
    model_id: &str,
    hint: Option<&str>,
) -> String {
    let uri = format!("{CUSTOM_PROVIDERS}/{provider_id}/models");
    let body = json!({"model_id": model_id, "display_label": model_id, "tier_hint": hint});
    let created = api.post(&uri, body).await;
    created.is(StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `+p` stores a key for provider `p`; `-p` deletes it.
#[tokio::test]
async fn key_mutations_heal_only_undispatchable_tiers() {
    for (ops, expected, why) in [
        (
            &["+anthropic"][..],
            CLAUDE,
            "compile default normal=kimi-k2.6 has no Moonshot key → healed to \
             sonnet; cheap/powerful already dispatch and stay put",
        ),
        (
            &["+moonshot"][..],
            KIMI,
            "cheap has no Moonshot hint match → first kimi row; powerful heals \
             to the powerful-hinted kimi-k3",
        ),
        (
            &["+deepseek"][..],
            ["deepseek-flash", "deepseek-flash", "deepseek-v4-pro"],
            "normal has no DeepSeek hint match → first row; powerful heals to \
             the powerful-hinted pro",
        ),
        (
            &["+moonshot", "+anthropic"][..],
            KIMI,
            "all three dispatch on the Moonshot key — a second key must not stomp",
        ),
        (
            &["+anthropic", "+moonshot", "-anthropic"][..],
            KIMI,
            "deleting a key heals to the remaining provider",
        ),
        (
            &["+anthropic", "-anthropic"][..],
            CLAUDE,
            "deleting the last key leaves no candidate; tiers keep healed values",
        ),
    ] {
        let api = authed().await;
        for op in ops {
            match op.split_at(1) {
                ("+", provider) => set_key(&api, provider).await,
                (_, provider) => delete(&api, &format!("{PROVIDER_KEYS}/{provider}")).await,
            }
        }
        assert_eq!(tiers(&api).await, expected, "{ops:?}: {why}");
    }
}

#[tokio::test]
async fn custom_provider_model_heals_all_tiers() {
    let api = authed().await;
    let id = create_custom_provider(&api, "OpenCode Zen").await;
    assert_eq!(
        tiers(&api).await,
        COMPILE_DEFAULTS,
        "a keyed provider with zero models offers no candidates"
    );
    add_custom_model(&api, &id, "glm-5", None).await;
    assert_eq!(tiers(&api).await, ["openai::glm-5"; 3]);
}

#[tokio::test]
async fn builtin_collision_custom_model_is_not_a_candidate() {
    let api = authed().await;
    let id = create_custom_provider(&api, "Kimi Mirror").await;
    // genai_name openai::kimi-k2.6 collides with the built-in, which keeps the
    // override slot — the row would spend the Moonshot BYOK key and never
    // reach this provider, so registering it is refused outright.
    let body = json!({ "model_id": "kimi-k2.6", "display_label": "kimi-k2.6" });
    let uri = format!("{CUSTOM_PROVIDERS}/{id}/models");
    api.post(&uri, body).await.is(StatusCode::CONFLICT);
    assert_eq!(tiers(&api).await, COMPILE_DEFAULTS);
}

#[tokio::test]
async fn wire_protocol_change_heals_renamed_genai_ids() {
    let api = authed().await;
    let id = create_custom_provider(&api, "OpenCode Zen").await;
    add_custom_model(&api, &id, "glm-5", None).await;
    // wire_protocol prefixes genai ids — the edit renames openai::glm-5 to
    // anthropic::glm-5, stranding the healed tiers on the old name.
    let body = json!({
        "display_name": "OpenCode Zen",
        "base_url": "https://1.1.1.1/v1/",
        "wire_protocol": "anthropic",
    });
    let uri = format!("{CUSTOM_PROVIDERS}/{id}");
    api.put(&uri, body).await.is(StatusCode::NO_CONTENT);
    assert_eq!(tiers(&api).await, ["anthropic::glm-5"; 3]);
}

#[tokio::test]
async fn removing_custom_models_heals_back_to_builtin() {
    for removes_provider in [false, true] {
        let api = authed().await;
        let pid = create_custom_provider(&api, "OpenCode Zen").await;
        let mid = add_custom_model(&api, &pid, "glm-5", None).await;
        set_key(&api, "anthropic").await; // dispatchable tiers → no stomp
        assert_eq!(tiers(&api).await[0], "openai::glm-5");
        let uri = if removes_provider {
            format!("{CUSTOM_PROVIDERS}/{pid}")
        } else {
            format!("/api/v1/custom-models/{mid}")
        };
        delete(&api, &uri).await;
        assert_eq!(tiers(&api).await, CLAUDE, "DELETE {uri}");
    }
}

/// Hint matches win per tier; a hint-less tier falls back to the first
/// candidate in creation order (the rowid tiebreak keeps same-second rows in
/// insertion order) — exercises the discovery-row plumbing.
#[tokio::test]
async fn heal_prefers_tier_hints_then_the_first_created_model() {
    for (models, expected) in [
        (
            [("glm-lite", Some("cheap")), ("glm-big", Some("powerful"))],
            ["openai::glm-lite", "openai::glm-lite", "openai::glm-big"],
        ),
        (
            [("glm-first", None), ("glm-second", None)],
            ["openai::glm-first"; 3],
        ),
    ] {
        let api = authed().await;
        set_key(&api, "moonshot").await; // kimi tiers keep adds no-op
        let pid = create_custom_provider(&api, "OpenCode Zen").await;
        for (model, hint) in models {
            add_custom_model(&api, &pid, model, hint).await;
        }
        delete(&api, &format!("{PROVIDER_KEYS}/moonshot")).await;
        assert_eq!(tiers(&api).await, expected, "{models:?}");
    }
}

#[tokio::test]
async fn explicit_dispatchable_choice_survives_key_mutation() {
    let api = authed().await;
    set_key(&api, "anthropic").await;
    let body = json!({"normal": "claude-haiku-4-5"});
    api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
    set_key(&api, "moonshot").await;
    assert_eq!(
        tiers(&api).await,
        ["claude-haiku-4-5", "claude-haiku-4-5", "claude-opus-4-8"]
    );
}

#[tokio::test]
async fn explicit_broken_choice_is_healed_on_next_key_mutation() {
    let api = authed().await;
    set_key(&api, "moonshot").await;
    // Valid model id, but no Anthropic key — POST accepts it (syntax-only check).
    let body = json!({"normal": "claude-sonnet-4-6"});
    api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
    assert_eq!(tiers(&api).await[1], "claude-sonnet-4-6");
    set_key(&api, "moonshot").await; // any key mutation re-runs heal
    assert_eq!(tiers(&api).await, KIMI);
}

#[tokio::test]
async fn heal_emits_per_tier_sse_events() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "heal-sse-tester").await;
    let acting_user_id = api.get("/api/v1/me").await.ok()["id"]
        .as_str()
        .unwrap()
        .to_string();
    set_key(&api, "moonshot").await;

    let mut healed_tiers = Vec::new();
    for event in drain(&mut rx) {
        if let SystemEvent::SettingsTierModelsUpdated {
            tier,
            model,
            set_by_user_id,
            ..
        } = event
        {
            let expected = if tier == "powerful" {
                "kimi-k3"
            } else {
                "kimi-k2.6"
            };
            assert_eq!(model.as_deref(), Some(expected));
            // Heal is a system action even when a user's mutation triggered
            // it; the client keys its notice toast on this attribution.
            assert_eq!(set_by_user_id, "system");
            assert_ne!(set_by_user_id, acting_user_id);
            healed_tiers.push(tier);
        }
    }
    // normal=kimi-k2.6 became dispatchable with the key itself — only the two
    // tiers still pointing at keyless Anthropic models get healed.
    healed_tiers.sort();
    assert_eq!(healed_tiers, vec!["cheap", "powerful"]);
}

#[tokio::test]
async fn heal_moving_default_tier_effort_emits_legacy_effort_event() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "heal-legacy-effort").await;
    let legacy = || async {
        let body = api.get("/api/v1/settings/reasoning-effort").await.body;
        body["value"].as_str().unwrap().to_string()
    };
    set_key(&api, "anthropic").await;
    set_key(&api, "moonshot").await;
    // Default tier normal on opus at xhigh (kimi-k2.6 does not offer xhigh).
    let body = json!({"normal": "claude-opus-4-8", "efforts": {"normal": "xhigh"}});
    api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
    let before = legacy().await;
    assert_eq!(before, "xhigh");
    let mut rx = events_tx.subscribe();
    // Deleting the Anthropic key heals normal to kimi-k2.6; xhigh is not in
    // its level set, so the stored effort normalizes and the alias moves.
    delete(&api, &format!("{PROVIDER_KEYS}/anthropic")).await;
    let after = legacy().await;
    assert_ne!(before, after, "scenario must move the legacy alias");
    let mut legacy_events = Vec::new();
    for event in drain(&mut rx) {
        if let SystemEvent::SettingsReasoningEffortUpdated {
            value,
            set_by_user_id,
        } = event
        {
            assert_eq!(set_by_user_id, "system");
            legacy_events.push(value);
        }
    }
    assert_eq!(legacy_events, vec![after]);
}

#[tokio::test]
async fn retired_tier_requires_explicit_reselection_even_with_an_anthropic_key() {
    use genai::{adapter::AdapterKind, resolver::AuthData};
    use saturn::{config, db, executor};
    let (app, state) = test_app_with_config_and_state(Default::default()).await;
    let api = Api::login(&app, "operator").await;
    let retired = "anthropic::claude-haiku-4-5";
    let byok = "claude-haiku-4-5";
    db::set_setting(&state.pool, db::TIER_KEY_NORMAL, retired)
        .await
        .unwrap();
    state.models_overrides.write().unwrap().insert(
        retired.into(),
        config::ModelOverride {
            retired: true,
            deny: true,
            ..Default::default()
        },
    );
    set_key(&api, "anthropic").await;
    assert_eq!(tiers(&api).await[1], retired);
    {
        let overrides = state.models_overrides.read().unwrap();
        let keys = &state.provider_keys;
        assert!(matches!(
            executor::check_provider_key_required(retired, keys, &overrides),
            Some(executor::ExecutorError::RetiredProvider)
        ));
        assert!(matches!(
            config::resolve_byok_auth(&overrides, keys, retired, AdapterKind::Anthropic),
            Some(AuthData::None)
        ));
        assert!(matches!(
            config::resolve_byok_auth(&overrides, keys, byok, AdapterKind::Anthropic),
            Some(AuthData::Key(_))
        ));
    }
    let rejected = api.post(TIER_MODELS, json!({"normal": retired})).await;
    rejected.is(StatusCode::BAD_REQUEST);
    let accepted = api.post(TIER_MODELS, json!({"normal": byok})).await;
    assert!(accepted.status.is_success(), "{}", accepted.text);
    assert_eq!(tiers(&api).await[1], byok);
}
