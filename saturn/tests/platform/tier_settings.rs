//! Settable tier defaults — DB-overlaid `[tiers]` settings.
//!
//! Locks the contract: partial POST updates persist to DB + in-memory
//! RwLock; DELETE reverts to config defaults (not allowed on /default);
//! unknown model/tier → 400; SSE emits per-tier deltas (`model: null` on
//! revert); loader falls back to config defaults for missing/unresolvable data.

use crate::common::{drain, test_app, test_app_authed, test_app_with_events, test_pool, Api};
use crate::support::app_as;
use axum::http::{Method, StatusCode};
use saturn::config::Config;
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use tokio::sync::broadcast;

const TIER_MODELS: &str = "/api/v1/settings/tier-models";
const DEFAULT_TIER: &str = "/api/v1/settings/models/default";
const EFFORT: &str = "/api/v1/settings/reasoning-effort";

async fn authed() -> Api {
    let (app, _pool, cookie) = test_app_authed().await;
    Api::new(&app, &cookie)
}

async fn post_ok(api: &Api, uri: &str, body: Value) {
    api.post(uri, body).await.is(StatusCode::NO_CONTENT);
}

async fn tier_models(api: &Api) -> Value {
    api.get(TIER_MODELS).await.ok()
}

async fn loaded_tiers(pool: &sqlx::SqlitePool) -> saturn::config::ResolvedTiers {
    db::get_tier_settings(pool, &Config::default(), &Vec::new(), &Default::default())
        .await
        .unwrap()
}

/// A heal reads the tiers long before it writes them.
#[tokio::test]
async fn a_tier_write_waits_for_a_running_heal() {
    let (api, state) = app_as(Config::default(), "operator").await;
    let normal = format!("{TIER_MODELS}/normal");
    for (method, uri, body) in [
        (
            Method::POST,
            TIER_MODELS,
            json!({"normal": "claude-sonnet-4-6"}),
        ),
        (Method::DELETE, &normal, Value::Null),
        (Method::POST, DEFAULT_TIER, json!({"tier": "powerful"})),
        (Method::POST, EFFORT, json!({"value": "high"})),
    ] {
        let before = tier_models(&api).await;
        let running = state.last_heal.lock().await;
        let mut write = Box::pin(api.call(method, uri, Some(body)));
        let wait = std::time::Duration::from_millis(200);
        let early = tokio::time::timeout(wait, &mut write).await;
        assert!(early.is_err(), "{uri} did not wait");
        let stored = loaded_tiers(&state.pool).await;
        assert_eq!(before["normal"], stored.normal_alias, "{uri}");
        assert_eq!(before["default_tier"], stored.default_tier, "{uri}");
        drop(running);
        write.await.is(StatusCode::NO_CONTENT);
        assert_ne!(tier_models(&api).await, before, "{uri}");
    }
}

/// Compile defaults from saturn.toml (concrete ids, no aliases); an
/// unmigrated DB gives every tier the legacy global effort (medium).
#[tokio::test]
async fn post_tier_models_persists_partial_updates_verbatim() {
    let defaults = json!({
        "cheap": "claude-haiku-4-5",
        "normal": "kimi-k2.6",
        "powerful": "claude-opus-4-8",
        "default_tier": "normal",
        "efforts": {"cheap": "medium", "normal": "medium", "powerful": "medium"},
    });
    let keys = ["cheap", "normal", "powerful", "default_tier", "efforts"];
    let body = tier_models(&authed().await).await;
    for key in keys {
        assert_eq!(body[key], defaults[key], "default {key}");
    }
    for (tier, model) in [
        ("normal", "claude-haiku-4-5"),
        // Raw `adapter::model` strings pass — genai passthrough validation.
        ("normal", "openai::gpt-4o"),
        ("normal", "deepseek-v4-flash"),
        ("normal", "deepseek::deepseek-v4-flash"),
        // Bare concrete version (no `::`, not a tier keyword) still validates.
        ("powerful", "claude-opus-4-7"),
    ] {
        let api = authed().await;
        let reply = api.post(TIER_MODELS, json!({ tier: model })).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{tier}={model}");
        let mut expected = defaults.clone();
        expected[tier] = json!(model);
        let body = tier_models(&api).await;
        for key in keys {
            assert_eq!(body[key], expected[key], "{key} after {tier}={model}");
        }
    }
}

#[tokio::test]
async fn post_tier_models_applies_sparse_and_combined_updates() {
    for (body, expected) in [
        (
            json!({"efforts": {"powerful": "max"}}),
            &[
                ("/efforts/powerful", "max"),
                ("/efforts/cheap", "medium"),
                ("/powerful", "claude-opus-4-8"),
            ][..],
        ),
        (
            json!({
                "cheap": "claude-opus-4-8",
                "default_tier": "cheap",
                "efforts": {"cheap": "xhigh", "normal": "low"}
            }),
            &[
                ("/cheap", "claude-opus-4-8"),
                ("/default_tier", "cheap"),
                ("/efforts/cheap", "xhigh"),
                ("/efforts/normal", "low"),
            ][..],
        ),
    ] {
        let api = authed().await;
        post_ok(&api, TIER_MODELS, body.clone()).await;
        let got = tier_models(&api).await;
        for (pointer, value) in expected {
            assert_eq!(got.pointer(pointer).unwrap(), value, "{body}: {pointer}");
        }
    }
}

#[tokio::test]
async fn post_tier_models_validation_failure_persists_nothing() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    // Valid model + default, but haiku can't take xhigh: whole request fails.
    let body = json!({
        "normal": "claude-opus-4-8",
        "default_tier": "powerful",
        "efforts": {"normal": "max", "cheap": "xhigh"}
    });
    let reply = api.post(TIER_MODELS, body).await;
    reply.code(StatusCode::BAD_REQUEST, "unsupported_effort");
    for key in [
        db::TIER_KEY_NORMAL,
        db::TIER_KEY_DEFAULT,
        db::TIER_EFFORT_KEY_NORMAL,
        db::TIER_EFFORT_KEY_CHEAP,
    ] {
        assert_eq!(db::get_setting(&pool, key).await.unwrap(), None, "{key}");
    }
    let body = tier_models(&api).await;
    assert_eq!(body["normal"], "kimi-k2.6");
    assert_eq!(body["default_tier"], "normal");
}

#[tokio::test]
async fn post_tier_models_rejects_invalid_requests_without_writing() {
    let api = authed().await;
    let before = tier_models(&api).await;
    for (body, code) in [
        (json!({"normal": "totally-fake-model"}), "unknown_model"),
        (json!({}), "empty_body"),
        (json!({"efforts": {}}), "empty_body"),
        // kimi-k2.6 (normal) has no xhigh: no silent clamp.
        (
            json!({"efforts": {"normal": "xhigh"}}),
            "unsupported_effort",
        ),
        // Validated against the *resulting* model.
        (
            json!({"powerful": "claude-haiku-4-5", "efforts": {"powerful": "max"}}),
            "unsupported_effort",
        ),
        // null is only valid for a non-adjustable model.
        (json!({"efforts": {"cheap": null}}), "unsupported_effort"),
        (
            json!({"efforts": {"cheap": "ultra"}}),
            "invalid_reasoning_effort",
        ),
        (json!({"default_tier": "spicy"}), "invalid_tier"),
    ] {
        let reply = api.post(TIER_MODELS, body.clone()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(reply.body["code"], code, "{body}: {}", reply.text);
        assert_eq!(tier_models(&api).await, before, "{body} wrote nothing");
    }
}

#[tokio::test]
async fn delete_tier_model_reverts_and_validates_the_tier() {
    let api = authed().await;
    post_ok(&api, TIER_MODELS, json!({"normal": "claude-haiku-4-5"})).await;
    let normal = format!("{TIER_MODELS}/normal");
    api.delete(&normal).await.is(StatusCode::NO_CONTENT);
    assert_eq!(
        tier_models(&api).await["normal"],
        "kimi-k2.6",
        "DELETE must revert to compile default"
    );
    let cheap = format!("{TIER_MODELS}/cheap");
    api.delete(&cheap).await.is(StatusCode::NO_CONTENT);
    let spicy = api.delete(&format!("{TIER_MODELS}/spicy")).await;
    spicy.code(StatusCode::NOT_FOUND, "unknown_tier");
}

#[tokio::test]
async fn default_tier_reads_persists_and_validates() {
    let api = authed().await;
    assert_eq!(
        api.get(DEFAULT_TIER).await.ok()["tier"],
        "normal",
        "default_model compile-default is 'normal'"
    );
    post_ok(&api, DEFAULT_TIER, json!({"tier": "powerful"})).await;
    assert_eq!(api.get(DEFAULT_TIER).await.ok()["tier"], "powerful");
    let spicy = api.post(DEFAULT_TIER, json!({"tier": "spicy"})).await;
    spicy.code(StatusCode::BAD_REQUEST, "invalid_tier");
}

#[tokio::test]
async fn tier_mutations_emit_sse_events() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "sse-tier-tester").await;

    let body = json!({"normal": "claude-haiku-4-5", "powerful": "claude-opus-4-8"});
    post_ok(&api, TIER_MODELS, body).await;
    let mut seen = Vec::new();
    for event in drain(&mut rx) {
        if let SystemEvent::SettingsTierModelsUpdated {
            tier,
            model,
            set_by_user_id,
            ..
        } = event
        {
            assert!(!set_by_user_id.is_empty());
            let expected = match tier.as_str() {
                "normal" => "claude-haiku-4-5",
                "powerful" => "claude-opus-4-8",
                _ => continue,
            };
            assert_eq!(model.as_deref(), Some(expected), "{tier}");
            seen.push(tier);
        }
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen,
        ["normal", "powerful"],
        "an event for each POSTed tier"
    );

    let normal = format!("{TIER_MODELS}/normal");
    api.delete(&normal).await.is(StatusCode::NO_CONTENT);
    let reverts: Vec<_> = drain(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::SettingsTierModelsUpdated { tier, model, .. } if tier == "normal" => {
                Some(model)
            }
            _ => None,
        })
        .collect();
    assert!(!reverts.is_empty(), "expected an event after DELETE");
    assert!(
        reverts.iter().all(Option::is_none),
        "DELETE must emit model: null, got {reverts:?}"
    );

    post_ok(&api, DEFAULT_TIER, json!({"tier": "powerful"})).await;
    let mut saw_default = false;
    for event in drain(&mut rx) {
        if let SystemEvent::SettingsDefaultTierUpdated {
            tier,
            set_by_user_id,
        } = event
        {
            assert_eq!(tier, "powerful");
            assert!(!set_by_user_id.is_empty());
            saw_default = true;
        }
    }
    assert!(saw_default, "expected SettingsDefaultTierUpdated event");
}

#[tokio::test]
async fn post_tier_models_emits_effort_and_default_events() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "sse-effort-tester").await;
    let body = json!({"default_tier": "powerful", "efforts": {"powerful": "max"}});
    post_ok(&api, TIER_MODELS, body).await;
    let mut tiers = Vec::new();
    let mut default = None;
    for event in drain(&mut rx) {
        match event {
            SystemEvent::SettingsTierModelsUpdated { tier, effort, .. } => {
                tiers.push((tier, effort))
            }
            SystemEvent::SettingsDefaultTierUpdated { tier, .. } => default = Some(tier),
            _ => {}
        }
    }
    assert_eq!(
        tiers,
        vec![("powerful".to_string(), Some("max".to_string()))]
    );
    assert_eq!(default.as_deref(), Some("powerful"));
}

#[tokio::test]
async fn settings_endpoints_require_session() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    for (method, uri) in [
        (Method::GET, TIER_MODELS.to_string()),
        (Method::POST, TIER_MODELS.to_string()),
        (Method::DELETE, format!("{TIER_MODELS}/normal")),
        (Method::GET, DEFAULT_TIER.to_string()),
        (Method::POST, DEFAULT_TIER.to_string()),
    ] {
        let reply = anon.call(method.clone(), &uri, Some(json!({}))).await;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must require session"
        );
    }
}

/// The loader fills missing keys and replaces unresolvable stored values
/// (WARN) with compile defaults.
#[tokio::test]
async fn get_tier_settings_falls_back_to_compile_defaults() {
    for (key, value) in [
        (db::TIER_KEY_CHEAP, "claude-haiku-4-5"),
        (db::TIER_KEY_NORMAL, "ghost-model-no-longer-exists"),
        (db::TIER_KEY_DEFAULT, "spicy"),
    ] {
        let pool = test_pool().await;
        db::set_setting(&pool, key, value).await.unwrap();
        let tiers = loaded_tiers(&pool).await;
        let got = [
            tiers.cheap_alias.as_str(),
            tiers.normal_alias.as_str(),
            tiers.powerful_alias.as_str(),
            tiers.default_tier.as_str(),
        ];
        assert_eq!(
            got,
            ["claude-haiku-4-5", "kimi-k2.6", "claude-opus-4-8", "normal"],
            "{key}={value}"
        );
    }
}

/// The dispatcher relies on `default_model` when `agent.model` is None.
#[tokio::test]
async fn default_tier_routing_selects_correct_resolved_model() {
    let (app, pool, cookie) = test_app_authed().await;
    let api = Api::new(&app, &cookie);
    post_ok(&api, TIER_MODELS, json!({"powerful": "claude-haiku-4-5"})).await;
    post_ok(&api, DEFAULT_TIER, json!({"tier": "powerful"})).await;

    let tiers = loaded_tiers(&pool).await;
    assert_eq!(tiers.default_tier, "powerful");
    assert_eq!(tiers.powerful_alias, "claude-haiku-4-5");
    assert_eq!(tiers.powerful, "claude-haiku-4-5");
    assert_eq!(
        tiers.default_model, "claude-haiku-4-5",
        "default_model must mirror the selected tier's resolved value"
    );
    assert_eq!(tiers.resolve(None).unwrap(), "claude-haiku-4-5");
}

/// Cheap/normal/powerful compile defaults must each be valid and resolve to
/// distinct genai models — else the tier system is degenerate.
#[test]
fn tier_compile_defaults_resolve_to_three_distinct_models() {
    let cfg = Config::default();
    let tiers = [&cfg.tiers.cheap, &cfg.tiers.normal, &cfg.tiers.powerful];
    for model in tiers {
        assert!(
            cfg.is_valid_model_value(model),
            "{model:?} must be a valid model"
        );
    }
    let [cheap, normal, powerful] = tiers.map(|model| cfg.resolve_model(model));
    assert_ne!(cheap, normal, "cheap and normal must resolve apart");
    assert_ne!(normal, powerful, "normal and powerful must resolve apart");
    assert_ne!(cheap, powerful, "cheap and powerful must resolve apart");
}

#[tokio::test]
async fn models_expose_reasoning_efforts_in_canonical_order() {
    let api = authed().await;
    let body = api.get("/api/v1/models").await.body;
    for (id, efforts) in [
        (
            "claude-opus-4-8",
            json!(["off", "low", "medium", "high", "xhigh", "max"]),
        ),
        ("claude-haiku-4-5", json!(["off", "low", "medium", "high"])),
        ("kimi-k3", json!(["low", "medium", "high"])),
    ] {
        let model = body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} listed"));
        assert_eq!(model["reasoning_efforts"], efforts, "{id}");
    }
}

#[tokio::test]
async fn post_tier_models_model_change_applies_middle_rule() {
    let api = authed().await;
    post_ok(&api, TIER_MODELS, json!({"efforts": {"powerful": "max"}})).await;
    // haiku has no max → middle level (medium).
    post_ok(&api, TIER_MODELS, json!({"powerful": "claude-haiku-4-5"})).await;
    assert_eq!(tier_models(&api).await["efforts"]["powerful"], "medium");

    // A supported stored effort survives the model change.
    post_ok(&api, TIER_MODELS, json!({"efforts": {"cheap": "high"}})).await;
    post_ok(&api, TIER_MODELS, json!({"cheap": "claude-opus-4-8"})).await;
    assert_eq!(tier_models(&api).await["efforts"]["cheap"], "high");
}

#[tokio::test]
async fn legacy_reasoning_effort_aliases_default_tier_effort() {
    let api = authed().await;
    post_ok(&api, EFFORT, json!({"value": "high"})).await;
    let body = tier_models(&api).await;
    assert_eq!(body["efforts"]["normal"], "high");
    assert_eq!(body["efforts"]["cheap"], "medium");
    assert_eq!(api.get(EFFORT).await.body["value"], "high");

    // Validated against the default tier's model (kimi-k2.6: no max).
    let max = api.post(EFFORT, json!({"value": "max"})).await;
    max.code(StatusCode::BAD_REQUEST, "unsupported_effort");

    // Follows the default tier.
    let body = json!({"default_tier": "powerful", "efforts": {"powerful": "xhigh"}});
    post_ok(&api, TIER_MODELS, body).await;
    assert_eq!(api.get(EFFORT).await.body["value"], "xhigh");
}

#[tokio::test]
async fn seed_tier_efforts_migrates_legacy_default_idempotently() {
    let pool = test_pool().await;
    let config = Config::default();
    db::set_setting(&pool, db::REASONING_EFFORT_KEY, "max")
        .await
        .unwrap();
    let discovered = Vec::new();
    let custom = Default::default();
    let seed = || db::seed_tier_efforts(&pool, &config, &discovered, &custom);
    let effort = |key| db::get_setting(&pool, key);
    seed().await.unwrap();
    // opus supports max; haiku/kimi-k2.6 don't → middle rule.
    for (key, value) in [
        (db::TIER_EFFORT_KEY_POWERFUL, "max"),
        (db::TIER_EFFORT_KEY_CHEAP, "medium"),
        (db::TIER_EFFORT_KEY_NORMAL, "medium"),
    ] {
        assert_eq!(effort(key).await.unwrap().as_deref(), Some(value), "{key}");
    }

    // Rerun after the legacy value changes leaves seeded keys alone.
    db::set_setting(&pool, db::REASONING_EFFORT_KEY, "low")
        .await
        .unwrap();
    seed().await.unwrap();
    let powerful = effort(db::TIER_EFFORT_KEY_POWERFUL).await.unwrap();
    assert_eq!(powerful.as_deref(), Some("max"));
    let tiers = loaded_tiers(&pool).await;
    assert_eq!(tiers.efforts.powerful.as_deref(), Some("max"));
    assert_eq!(tiers.reasoning_effort, "medium"); // default tier = normal
}

fn legacy_effort_events(rx: &mut broadcast::Receiver<SystemEvent>) -> Vec<String> {
    let mut out = Vec::new();
    for event in drain(rx) {
        if let SystemEvent::SettingsReasoningEffortUpdated { value, .. } = event {
            out.push(value);
        }
    }
    out
}

/// Legacy UI: any route that moves the default-tier effort alias must
/// emit `settings.reasoning_effort_updated` so open legacy sessions refresh.
#[tokio::test]
async fn default_tier_effort_changes_emit_legacy_reasoning_effort_event() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "sse-legacy-effort").await;
    let legacy = || async {
        let body = api.get(EFFORT).await.body;
        body["value"].as_str().unwrap().to_string()
    };
    let start = legacy().await;

    // Non-default tier effort: alias unchanged, no legacy event.
    let other = if start == "low" { "high" } else { "low" };
    post_ok(&api, TIER_MODELS, json!({"efforts": {"cheap": other}})).await;
    assert!(legacy_effort_events(&mut rx).is_empty());

    // Default moved via /models/default to a tier with a different effort.
    post_ok(&api, DEFAULT_TIER, json!({"tier": "cheap"})).await;
    assert_eq!(legacy_effort_events(&mut rx), vec![other.to_string()]);
    assert_eq!(legacy().await, other);

    // Default-tier effort changed via /tier-models.
    post_ok(&api, TIER_MODELS, json!({"efforts": {"cheap": start}})).await;
    assert_eq!(legacy_effort_events(&mut rx), vec![start.clone()]);

    // Re-selecting the same default: no change, no event.
    post_ok(&api, DEFAULT_TIER, json!({"tier": "cheap"})).await;
    assert!(legacy_effort_events(&mut rx).is_empty());
}
