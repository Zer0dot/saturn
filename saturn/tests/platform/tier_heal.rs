//! Tier self-heal — provider-key and custom-provider mutations re-point any
//! tier stuck on an un-dispatchable model, so tier defaults always dispatch.

use crate::common::{
    drain, test_app_authed, test_app_with_config_and_state, test_app_with_events, wait_until, Api,
    WAIT_DEADLINE,
};
use crate::support::app_as;
use axum::http::StatusCode;
use saturn::api::{heal_broken_tiers, refresh_model_listings, AppState};
use saturn::config::{Config, ModelConfig, BUILTIN_MODELS};
use saturn::db;
use saturn::events::SystemEvent;
use saturn::executor::{check_provider_key_required, ExecutorError};
use saturn::model_discovery::DiscoveredModel;
use saturn::provider_keys::{ProviderKeys, ProviderName};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROVIDER_KEYS: &str = "/api/v1/provider-keys";
const TIER_MODELS: &str = "/api/v1/settings/tier-models";
const CUSTOM_PROVIDERS: &str = "/api/v1/custom-providers";
const CLAUDE: [&str; 3] = ["claude-haiku-4-5", "claude-sonnet-4-6", "claude-opus-4-8"];
const KIMI: [&str; 3] = ["kimi-k2.6", "kimi-k2.6", "kimi-k3"];
const COMPILE_DEFAULTS: [&str; 3] = ["claude-haiku-4-5", "kimi-k2.6", "claude-opus-4-8"];
const GPT: [&str; 3] = ["gpt-6-luna", "gpt-6.2-sol", "gpt-6.3-astra"];

/// What an OpenAI key may list; the API promises no order.
const OPENAI_LISTING: &[&str] = &[
    "gpt-6.3-codex",
    "gpt-5.5-pro",
    "gpt-4o",
    "gpt-6.2-astra",
    "gpt-6.4-cyber",
    "gpt-6-luna",
    "gpt-6.1-terra",
    "gpt-6.3-astra",
    "gpt-5.5",
    "gpt-6.2-sol",
    "gpt-5.4-mini",
    "gpt-audio-7",
    "text-embedding-7-large",
];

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

/// Waits for the heal that follows a listing.
async fn healed(api: &Api, expected: [&str; 3]) {
    let what = format!("tiers become {expected:?}");
    let done = || async { tiers(api).await == expected };
    wait_until(&what, WAIT_DEADLINE, done).await;
}

/// An OpenAI models endpoint that lists `ids`.
async fn mount_listing(server: &MockServer, ids: &[&str]) {
    let data: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
        .mount(server)
        .await;
}

/// A canvas after only saving an OpenAI key that lists `ids`.
async fn openai_canvas(
    mut config: Config,
    ids: &[&str],
    expected: [&str; 3],
) -> (Api, AppState, MockServer) {
    let server = MockServer::start().await;
    mount_listing(&server, ids).await;
    config.discovery.openai_models_url = server.uri();
    let (api, state) = app_as(config, "operator").await;
    set_key(&api, "openai").await;
    healed(&api, expected).await;
    (api, state, server)
}

async fn store_tiers(state: &AppState, models: [&str; 3]) {
    for ((_, key, _), model) in db::TIER_KEYS.into_iter().zip(models) {
        db::set_setting(&state.pool, key, model).await.unwrap();
    }
}

/// Stores `provider`'s key and the listing of an earlier run, without a refresh.
fn connect(state: &AppState, provider: ProviderName, listed: &[&str]) {
    let mut keys = state.provider_keys.write().unwrap();
    keys.set(provider, "sk-test".into());
    let mut models = state.discovered_models.write().unwrap();
    models.extend(listed.iter().map(|id| DiscoveredModel {
        id: id.to_string(),
        display_name: id.to_string(),
        provider,
        max_input_tokens: None,
        max_output_tokens: None,
        supports_thinking: None,
    }));
}

/// The provider whose missing key stops an agent without its own model.
fn missing_key(state: &AppState) -> Option<String> {
    let model = state.tiers.read().unwrap().default_model.clone();
    let overrides = state.models_overrides.read().unwrap();
    match check_provider_key_required(&model, &state.provider_keys, &overrides) {
        Some(ExecutorError::MissingProviderKey { adapter }) => Some(adapter),
        None => None,
        Some(other) => panic!("{other}"),
    }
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
async fn a_retired_tier_heals_like_one_without_a_key() {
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
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await[1], retired, "nothing else is connected");
    set_key(&api, "anthropic").await;
    assert_eq!(tiers(&api).await, CLAUDE);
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

#[tokio::test]
async fn a_lone_openai_key_heals_onto_general_purpose_models() {
    for (listed, expected, why) in [
        (
            OPENAI_LISTING,
            GPT,
            "each tier gets the newest model of its size, never a specialised one",
        ),
        (
            &[
                "gpt-5.5-2026-04-23",
                "gpt-5.4-nano",
                "gpt-5.5",
                "gpt-5.4-mini",
            ],
            ["gpt-5.4-mini", "gpt-5.5", "gpt-5.5"],
            "without a larger line powerful shares the newest undated model",
        ),
        (
            &["gpt-6.3-astra", "gpt-5.5"],
            ["gpt-5.5", "gpt-5.5", "gpt-6.3-astra"],
            "without a small model cheap never takes the most expensive one",
        ),
        (
            &[
                "chat-latest",
                "gpt-4o-mini",
                "o3",
                "gpt-3.5-turbo",
                "gpt-4o",
                "ft:gpt-4o:acme::id",
            ],
            ["openai::gpt-4o-mini", "openai::gpt-4o", "openai::gpt-4o"],
            "Chat rows keep their namespace; an unversioned id is a last resort",
        ),
    ] {
        let reversed: Vec<&str> = listed.iter().rev().copied().collect();
        for listed in [listed, &reversed] {
            let (_api, state, _server) = openai_canvas(Config::default(), listed, expected).await;
            assert_eq!(missing_key(&state), None, "{listed:?}: {why}");
        }
    }
}

#[tokio::test]
async fn specialised_models_alone_are_no_default() {
    let listed = ["gpt-6.3-codex", "gpt-5.5-pro", "gpt-6.4-cyber"];
    let (api, state, _server) = openai_canvas(Config::default(), &listed, COMPILE_DEFAULTS).await;
    let landed = || async { state.discovered_models.read().unwrap().len() == listed.len() };
    wait_until("the listing lands", WAIT_DEADLINE, landed).await;
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await, COMPILE_DEFAULTS);
    assert_eq!(missing_key(&state).as_deref(), Some("moonshot"));
}

#[tokio::test]
async fn a_manual_discovery_answers_once_the_tiers_have_healed() {
    let server = MockServer::start().await;
    let mut config = Config::default();
    config.discovery.openai_models_url = server.uri();
    let (api, _state) = app_as(config, "operator").await;
    set_key(&api, "openai").await;
    let failed = || async { server.received_requests().await.unwrap().len() == 1 };
    wait_until("the listing fails", WAIT_DEADLINE, failed).await;
    assert_eq!(tiers(&api).await, COMPILE_DEFAULTS);

    mount_listing(&server, OPENAI_LISTING).await;
    let discover = format!("{PROVIDER_KEYS}/openai/discover");
    api.post(&discover, json!({})).await.ok();
    assert_eq!(tiers(&api).await, GPT);
}

/// Another canvas's write can make a store reload drop the key from memory.
#[tokio::test]
async fn a_saved_key_is_listed_even_if_memory_loses_it_meanwhile() {
    let server = MockServer::start().await;
    mount_listing(&server, OPENAI_LISTING).await;
    let mut config = Config::default();
    config.discovery.openai_models_url = server.uri();
    let (api, state) = app_as(config, "operator").await;
    let keys = &state.provider_keys;
    let heal = state.last_heal.lock().await;
    let reload = async {
        let saved = || async { keys.read().unwrap().get(ProviderName::OpenAI).is_some() };
        wait_until("the key is saved", WAIT_DEADLINE, saved).await;
        *keys.write().unwrap() = ProviderKeys::empty();
        drop(heal);
    };
    tokio::join!(set_key(&api, "openai"), reload);
    let listed = || async { !state.discovered_models.read().unwrap().is_empty() };
    wait_until("the listing lands", WAIT_DEADLINE, listed).await;
}

/// The first heal finds what an earlier run stored. A namespaced Responses id
/// runs on Chat, which refuses its tools, so none is picked.
#[tokio::test]
async fn startup_heals_on_the_stored_listing_and_again_on_the_fresh_one() {
    for (stored, first) in [
        (&[][..], COMPILE_DEFAULTS),
        (&["openai::gpt-6.2-sol", "openai::gpt-4o"], COMPILE_DEFAULTS),
        (&["gpt-5"], ["gpt-5"; 3]),
    ] {
        let server = MockServer::start().await;
        mount_listing(&server, OPENAI_LISTING).await;
        let mut config = Config::default();
        config.discovery.openai_models_url = server.uri();
        let (api, state) = app_as(config, "operator").await;
        connect(&state, ProviderName::OpenAI, stored);
        heal_broken_tiers(&state).await;
        assert_eq!(tiers(&api).await, first, "{stored:?}");
        refresh_model_listings(&state);
        healed(&api, GPT).await;
    }
}

/// The stored listing serves the new key until its own arrives.
#[tokio::test]
async fn tiers_leave_the_models_a_replaced_key_does_not_list() {
    const SHARED: &str = "openai::o3";
    for (listed, picks, chosen, relisted, expected) in [
        (
            OPENAI_LISTING,
            GPT,
            "gpt-5.5",
            &["gpt-7-luna", "gpt-7-sol", "gpt-5.5"][..],
            ["gpt-7-luna", "gpt-5.5", "gpt-7-sol"],
        ),
        (
            &["gpt-4o-mini", "gpt-4o", "o3"],
            ["openai::gpt-4o-mini", "openai::gpt-4o", "openai::gpt-4o"],
            SHARED,
            &["gpt-4.1-mini", "gpt-4.1", "o3"],
            ["openai::gpt-4.1-mini", SHARED, "openai::gpt-4.1"],
        ),
    ] {
        let (api, state, server) = openai_canvas(Config::default(), listed, picks).await;
        let body = json!({ "normal": chosen });
        api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
        delete(&api, &format!("{PROVIDER_KEYS}/openai")).await;
        server.reset().await;
        mount_listing(&server, relisted).await;
        set_key(&api, "openai").await;
        healed(&api, expected).await;

        let body = json!({"default_tier": "powerful"});
        api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
        assert_eq!(tiers(&api).await, expected, "a settings write keeps them");
        assert_eq!(missing_key(&state), None);
    }
}

/// A custom provider serves its name without the listing, and an id that no
/// refresh listed is the user's own choice.
#[tokio::test]
async fn a_new_listing_keeps_tiers_it_never_backed() {
    let listed = &["gpt-4o", "gpt-4o-mini"];
    let picks = ["openai::gpt-4o-mini", "openai::gpt-4o", "openai::gpt-4o"];
    let (api, state, server) = openai_canvas(Config::default(), listed, picks).await;
    let id = create_custom_provider(&api, "Gateway").await;
    add_custom_model(&api, &id, "gpt-4o", None).await;
    let chosen = ["openai::gpt-4o", "openai::unlisted", "openai::gpt-4o-mini"];
    store_tiers(&state, chosen).await;
    server.reset().await;
    mount_listing(&server, &["gpt-4.1"]).await;
    let discover = format!("{PROVIDER_KEYS}/openai/discover");
    api.post(&discover, json!({})).await.ok();
    // Both providers back a tier; custom ones come first.
    healed(
        &api,
        ["openai::gpt-4o", "openai::unlisted", "openai::gpt-4o"],
    )
    .await;
}

#[tokio::test]
async fn discovered_tiers_follow_the_connected_keys() {
    let (api, state, _server) = openai_canvas(Config::default(), OPENAI_LISTING, GPT).await;
    let listing = db::get_discovered_models(&state.pool).await.unwrap();
    let restarted =
        db::get_tier_settings(&state.pool, &state.config, &listing, &Default::default())
            .await
            .unwrap();
    let restarted = [restarted.cheap, restarted.normal, restarted.powerful];
    assert_eq!(restarted, GPT, "discovered picks survive a restart");

    set_key(&api, "anthropic").await;
    assert_eq!(tiers(&api).await, GPT, "working tiers ignore a second key");

    delete(&api, &format!("{PROVIDER_KEYS}/openai")).await;
    assert_eq!(tiers(&api).await, CLAUDE, "a removed provider heals again");
    delete(&api, &format!("{PROVIDER_KEYS}/anthropic")).await;
    assert_eq!(
        tiers(&api).await,
        CLAUDE,
        "a listing without a key is no use"
    );
    assert_eq!(missing_key(&state).as_deref(), Some("anthropic"));

    set_key(&api, "openai").await;
    assert_eq!(tiers(&api).await, GPT, "the stored listing serves at once");
    assert_eq!(missing_key(&state), None);
}

#[tokio::test]
async fn heal_without_any_key_keeps_the_tiers_and_the_missing_key_error() {
    let (api, state) = app_as(Config::default(), "operator").await;
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await, COMPILE_DEFAULTS);
    assert_eq!(missing_key(&state).as_deref(), Some("moonshot"));
}

#[tokio::test]
async fn an_explicit_discovered_choice_survives_heals() {
    let (api, _state, _server) = openai_canvas(Config::default(), OPENAI_LISTING, GPT).await;
    let body = json!({"normal": "gpt-6.3-codex", "powerful": "claude-opus-4-8"});
    api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
    set_key(&api, "moonshot").await;
    assert_eq!(
        tiers(&api).await,
        ["gpt-6-luna", "gpt-6.3-codex", "gpt-6.3-astra"],
        "only the tier without a key moves"
    );
}

/// Gemini precedes OpenAI in preference order and hints a model for every
/// tier; a provider that already backs a tier still wins.
#[tokio::test]
async fn broken_tiers_join_the_provider_of_a_working_tier() {
    let (api, _state, _server) = openai_canvas(Config::default(), OPENAI_LISTING, GPT).await;
    for provider in ["gemini", "moonshot"] {
        set_key(&api, provider).await;
    }
    let body = json!({"normal": "kimi-k2.6", "powerful": "kimi-k3"});
    api.post(TIER_MODELS, body).await.is(StatusCode::NO_CONTENT);
    delete(&api, &format!("{PROVIDER_KEYS}/moonshot")).await;
    assert_eq!(tiers(&api).await, GPT);
}

/// Each custom model gets its own provider, in creation order.
#[tokio::test]
async fn broken_tiers_share_one_preferred_provider() {
    use ProviderName::{Anthropic, DeepSeek, Gemini, Moonshot, OpenAI};
    const PREVIEW: &str = "gemini::gemini-3.1-pro-preview";
    const CODEX: &str = "gpt-6.3-codex";
    let glm = &[("glm-5", None), ("glm-big", Some("powerful"))][..];
    for (custom, connected, stored, expected, why) in [
        (
            &[][..],
            &[(Moonshot, &[][..]), (Gemini, &[])][..],
            COMPILE_DEFAULTS,
            KIMI,
            "normal works on Moonshot",
        ),
        (
            &[],
            &[(Moonshot, &[]), (Gemini, &[])],
            ["claude-haiku-4-5", "gemini-3.6-flash", "claude-opus-4-8"],
            [
                "gemini-3.5-flash-lite",
                "gemini-3.6-flash",
                "gemini-3.7-flash",
            ],
            "normal works on Gemini, which comes after Moonshot",
        ),
        (
            &[],
            &[(Moonshot, &[]), (Gemini, &[PREVIEW])],
            ["claude-haiku-4-5", PREVIEW, PREVIEW],
            ["gemini-3.5-flash-lite", PREVIEW, PREVIEW],
            "a working model that built-ins outrank still names its provider",
        ),
        (
            &[],
            &[(Anthropic, &[]), (OpenAI, OPENAI_LISTING)],
            ["kimi-k2.6", CODEX, CODEX],
            ["gpt-6-luna", CODEX, CODEX],
            "so does a specialised one",
        ),
        (
            glm,
            &[(OpenAI, OPENAI_LISTING)],
            COMPILE_DEFAULTS,
            ["openai::glm-5"; 3],
            "the oldest custom provider beats a later hint and a listing",
        ),
        (
            glm,
            &[],
            ["claude-haiku-4-5", "openai::glm-big", "claude-opus-4-8"],
            ["openai::glm-big"; 3],
            "a custom provider in use beats an older one",
        ),
        (
            &[],
            &[(DeepSeek, &["deepseek::deepseek-v9"])],
            COMPILE_DEFAULTS,
            ["deepseek-flash", "deepseek-flash", "deepseek-v4-pro"],
            "visible built-ins hide the listing from heals",
        ),
    ] {
        let (api, state) = app_as(Config::default(), "operator").await;
        for &(model, hint) in custom {
            let id = create_custom_provider(&api, model).await;
            add_custom_model(&api, &id, model, hint).await;
        }
        for &(provider, listed) in connected {
            connect(&state, provider, listed);
        }
        store_tiers(&state, stored).await;
        heal_broken_tiers(&state).await;
        assert_eq!(tiers(&api).await, expected, "{why}");
    }
}

#[tokio::test]
async fn heal_skips_discovered_models_the_catalog_hides_or_another_owner_names() {
    let (api, state, _server) = openai_canvas(Config::default(), OPENAI_LISTING, GPT).await;
    let mut hidden = db::HiddenModels::new();
    // Hidden while discovery still listed it under a namespace.
    hidden.insert("openai".into(), vec!["openai::gpt-6.2-sol".into()]);
    db::set_hidden_models(&state.pool, &hidden).await.unwrap();
    db::set_setting(&state.pool, db::TIER_KEY_NORMAL, "kimi-k2.6")
        .await
        .unwrap();
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await[1], "gpt-6.1-terra");

    let listing = &state.discovered_models;
    listing.write().unwrap().retain(|m| m.id != "gpt-6.1-terra");
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await[1], "gpt-5.5", "its pick left the listing");

    let mut config = Config::default();
    let owner = ModelConfig {
        adapter: "openai".into(),
        model_name: "gpt-4o".into(),
        endpoint: None,
        api_key_env: Some("OPERATOR_KEY".into()),
        byok_provider: None,
    };
    config.models.insert("operator-model".into(), owner);
    openai_canvas(
        config,
        &["gpt-4o", "gpt-4o-mini"],
        ["openai::gpt-4o-mini"; 3],
    )
    .await;
}

/// Hiding every built-in leaves the provider's discovered models, but not a
/// snapshot of a hidden one.
#[tokio::test]
async fn heal_uses_discovered_models_once_the_built_ins_are_hidden() {
    let (api, state) = app_as(Config::default(), "operator").await;
    let builtins: Vec<_> = BUILTIN_MODELS.iter().map(|m| m.id.to_string()).collect();
    let mut hidden = db::HiddenModels::new();
    for provider in ["anthropic", "gemini"] {
        hidden.insert(provider.into(), builtins.clone());
    }
    db::set_hidden_models(&state.pool, &hidden).await.unwrap();
    let ids = [
        "claude-haiku-4-5-20251001",
        "claude-opus-5-20261101",
        "claude-opus-5",
        "claude-sonnet-5",
    ];
    connect(&state, ProviderName::Anthropic, &ids);
    // Only the unkeyed tier is broken: the others name hidden, working models.
    heal_broken_tiers(&state).await;
    assert_eq!(
        tiers(&api).await,
        ["claude-haiku-4-5", "claude-sonnet-5", "claude-opus-4-8"]
    );
    store_tiers(&state, ["kimi-k2.6", "claude-sonnet-5", "kimi-k2.6"]).await;
    heal_broken_tiers(&state).await;
    assert_eq!(
        tiers(&api).await,
        ["claude-sonnet-5", "claude-sonnet-5", "claude-opus-5"]
    );

    let keys = &state.provider_keys;
    keys.write().unwrap().remove(ProviderName::Anthropic);
    let (lite, flash) = ["gemini::gemini-3.8-flash-lite", "gemini::gemini-3.8-flash"].into();
    let ids = ["gemini::gemma-4-31b-it", lite, flash];
    connect(&state, ProviderName::Gemini, &ids);
    heal_broken_tiers(&state).await;
    assert_eq!(tiers(&api).await, [lite, flash, flash]);
}
