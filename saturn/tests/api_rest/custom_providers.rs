//! `/api/v1/custom-providers` + `GET /models` merge: CRUD (key encrypted,
//! never echoed — `has_key` only), custom models in discovery, SSRF base_url
//! validation (IP-literal URLs so it needs no DNS or SSRF test-bypass env),
//! `models.updated` on mutation, and the resolver path where a custom
//! `resolved_key` wins over the adapter-derived BYOK slot.

use crate::common::{
    drain, test_app_with_config, test_app_with_events, test_credential_key, test_pool, Api,
};
use axum::http::StatusCode;
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::{resolve_byok_auth, ModelOverride};
use saturn::db;
use saturn::events::SystemEvent;
use saturn::executor::check_provider_key_required;
use saturn::media_capabilities::Modalities;
use saturn::model_discovery::DiscoveryMeta;
use saturn::provider_keys::{ProviderKeys, ProviderName};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

const PROVIDERS: &str = "/api/v1/custom-providers";
const MODALITIES: &str = "/api/v1/models/input-modalities";

/// Create a provider, returning its id (public IP-literal base URL skips DNS).
async fn create_provider(api: &Api, display_name: &str, key: &str) -> String {
    let body = json!({
        "display_name": display_name,
        "base_url": "https://1.1.1.1/v1/",
        "api_key": key,
    });
    let created = api.post(PROVIDERS, body).await.is(StatusCode::CREATED);
    created["id"]
        .as_str()
        .expect("create returns id")
        .to_string()
}

/// Registers `model_id` (labelled with itself) under provider `pid`.
async fn add_model(api: &Api, pid: &str, model_id: &str) {
    let body = json!({ "model_id": model_id, "display_label": model_id });
    let uri = format!("{PROVIDERS}/{pid}/models");
    api.post(&uri, body).await.is(StatusCode::CREATED);
}

async fn models(api: &Api) -> Value {
    api.get("/api/v1/models").await.ok()
}

fn listed<'a>(body: &'a Value, genai: &str) -> &'a Value {
    body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["genai_name"] == genai)
        .unwrap_or_else(|| panic!("{genai} listed"))
}

fn saw_models_updated(rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>) -> bool {
    drain(rx)
        .iter()
        .any(|ev| matches!(ev, SystemEvent::ModelsUpdated { .. }))
}

#[tokio::test]
async fn create_lists_emits_models_updated_and_never_leaks_key() {
    let (app, _pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let mut rx = events_tx.subscribe();
    let id = create_provider(&api, "OpenCode Zen", "sk-zen-do-not-leak").await;
    assert!(
        saw_models_updated(&mut rx),
        "ModelsUpdated must fire on custom-provider create"
    );

    let body = api.get(PROVIDERS).await.ok();
    let providers = body["providers"].as_array().expect("providers array");
    assert_eq!(providers.len(), 1);
    let p = &providers[0];
    assert_eq!(p["id"].as_str(), Some(id.as_str()));
    assert_eq!(p["display_name"], "OpenCode Zen");
    assert_eq!(p["base_url"], "https://1.1.1.1/v1/");
    assert_eq!(p["wire_protocol"], "openai");
    assert_eq!(p["has_key"], true);
    assert!(
        !body.to_string().contains("sk-zen-do-not-leak"),
        "API key leaked into list response"
    );
}

#[tokio::test]
async fn added_model_is_dispatchable_until_its_provider_is_deleted() {
    let (api, _pool) = Api::authed().await;
    let id = create_provider(&api, "OpenCode Zen", "sk-zen").await;
    let body =
        json!({ "model_id": "gpt-5.5", "display_label": "GPT-5.5", "tier_hint": "powerful" });
    let uri = format!("{PROVIDERS}/{id}/models");
    api.post(&uri, body).await.is(StatusCode::CREATED);

    let body = models(&api).await;
    let entry = listed(&body, "openai::gpt-5.5");
    assert_eq!(entry["id"], "openai::gpt-5.5");
    assert_eq!(entry["source"], "custom");
    assert_eq!(entry["group"], "OpenCode Zen");
    assert_eq!(entry["label"], "GPT-5.5");
    assert_eq!(entry["tier_hint"], "powerful");
    // Provider has a key → dispatchable.
    assert_eq!(entry["dispatchable"], true);

    let uri = format!("{PROVIDERS}/{id}");
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    let has_custom = models(&api).await["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["source"] == "custom");
    assert!(
        !has_custom,
        "custom model must cascade-delete with its provider"
    );
}

/// Two providers share a display_name; each custom entry carries its own
/// stable provider_id so a client can group rows without merging them.
#[tokio::test]
async fn get_models_exposes_provider_id_and_splits_same_named_providers() {
    let (api, _pool) = Api::authed().await;
    let id_a = create_provider(&api, "Gateway", "sk-a").await;
    let id_b = create_provider(&api, "Gateway", "sk-b").await;
    assert_ne!(id_a, id_b);
    add_model(&api, &id_a, "glm-5.1").await;
    add_model(&api, &id_b, "qwen").await;

    let body = models(&api).await;
    let a = listed(&body, "openai::glm-5.1");
    assert_eq!(a["provider_id"], json!(id_a));
    assert_eq!(a["group"], "Gateway");
    assert_eq!(listed(&body, "openai::qwen")["provider_id"], json!(id_b));

    // Built-ins never carry provider_id (skipped when None).
    let models = body["models"].as_array().unwrap();
    let opus = models
        .iter()
        .find(|m| m["id"] == "claude-opus-4-8")
        .unwrap();
    assert!(opus.get("provider_id").is_none());
}

#[tokio::test]
async fn create_rejects_non_https_and_private_base_urls() {
    let (api, _pool) = Api::authed().await;
    for bad in [
        "http://1.1.1.1/v1/",          // not https
        "https://127.0.0.1/v1/",       // loopback
        "https://10.0.0.1/v1/",        // RFC1918 private
        "https://169.254.169.254/v1/", // link-local (cloud metadata)
    ] {
        let body = json!({ "display_name": "x", "base_url": bad, "api_key": "sk" });
        let reply = api.post(PROVIDERS, body).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "base_url {bad} must be rejected"
        );
    }
}

#[tokio::test]
async fn add_duplicate_model_returns_409_and_namespace_rejected() {
    let (api, _pool) = Api::authed().await;
    let id = create_provider(&api, "Zen", "sk-zen").await;
    let url = format!("{PROVIDERS}/{id}/models");

    for (model_id, label, status) in [
        ("gpt-5.5", "GPT-5.5", StatusCode::CREATED),
        ("gpt-5.5", "again", StatusCode::CONFLICT),
        ("openai::gpt-5.5", "bad", StatusCode::BAD_REQUEST),
    ] {
        let body = json!({ "model_id": model_id, "display_label": label });
        let reply = api.post(&url, body).await;
        assert_eq!(reply.status, status, "{model_id} ({label})");
    }
}

#[tokio::test]
async fn list_custom_model_overrides_carries_normalized_endpoint_and_decrypted_key() {
    let pool = test_pool().await;
    let ck = test_credential_key();
    // base_url stored WITHOUT a trailing slash — load must normalize it.
    let url = "https://opencode.ai/zen/v1";
    let pid = db::insert_custom_provider(&pool, &ck, "Zen", url, "openai", Some("sk-zen-secret"))
        .await
        .unwrap();
    db::insert_custom_model(&pool, &pid, "gpt-5.5", "GPT-5.5", Some("powerful"))
        .await
        .unwrap();

    let overrides = db::list_custom_model_overrides(&pool, &ck, true)
        .await
        .unwrap();
    let (_, ovr) = overrides
        .iter()
        .find(|(name, _)| name == "openai::gpt-5.5")
        .expect("custom model in override set");
    assert_eq!(
        ovr.endpoint.as_deref(),
        Some("https://opencode.ai/zen/v1/"),
        "endpoint must be normalized with a trailing slash for genai Url::join"
    );
    assert_eq!(
        ovr.resolved_key.as_deref(),
        Some("sk-zen-secret"),
        "decrypted key must reach the resolver as resolved_key"
    );
}

#[test]
fn resolve_byok_auth_uses_custom_resolved_key_over_adapter_slot() {
    // Even with the OpenAI BYOK slot set, the custom model's own key must win.
    let custom = ModelOverride {
        endpoint: Some("https://opencode.ai/zen/v1/".to_string()),
        resolved_key: Some("sk-custom-wins".to_string()),
        ..Default::default()
    };
    let overrides = HashMap::from([("openai::gpt-5.5".to_string(), custom)]);
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::OpenAI, "sk-openai-byok".into());
    let keys = Arc::new(RwLock::new(store));

    let auth = resolve_byok_auth(&overrides, &keys, "openai::gpt-5.5", AdapterKind::OpenAI)
        .expect("custom model must override auth");
    match auth {
        AuthData::Key(v) => assert_eq!(v, "sk-custom-wins"),
        other => panic!("expected AuthData::Key(sk-custom-wins), got {other:?}"),
    }
}

/// A known image model can use its declared wire format; names that belong
/// to other adapters or unknown models do not inherit media.
#[tokio::test]
async fn get_models_follows_known_model_and_declared_wire() {
    let (api, _pool) = Api::authed().await;
    let long_id = format!("claude-opus-{}", "9".repeat(513 - "claude-opus-".len()));
    let rows = vec![
        ("openai", "deepseek-chat", false),
        ("openai", "glm-5.1", false),
        ("openai", "gemini-2.5-pro", false),
        ("openai", "claude-opus-9-1", false),
        ("openai", "gpt-4o", true),
        ("openai", "gpt-4o-2024-08-06", true),
        ("openai", "gpt-4o-2027-01-01", true),
        ("openai", "gpt-4o-search-2027-01-01", false),
        ("openai", "gpt-4o-mini", true),
        ("openai", "gpt-4o-transcribe", false),
        ("openai", "gpt-4o-mini-transcribe", false),
        ("openai", "gpt-4o-mini-tts", false),
        ("openai", "gpt-4o-mini-tts-2025-12-15", false),
        ("openai", "gpt-6-sol", false),
        ("openai_resp", "gpt-4o", true),
        ("openai_resp", "gpt-4o-mini", true),
        ("openai_resp", "gpt-4o-transcribe", false),
        ("openai_resp", "gpt-4o-mini-transcribe", false),
        ("openai_resp", "gpt-4o-mini-tts", false),
        ("openai_resp", "gpt-4o-mini-tts-2025-12-15", false),
        ("openai_resp", "gpt-6-sol", true),
        ("openai_resp", "gpt-7.2-sol", true),
        ("openai_resp", "gpt-6-terra", true),
        ("openai_resp", "gpt-7.2-terra", true),
        ("openai_resp", "gpt-6-luna", true),
        ("openai_resp", "gpt-7.2-luna", true),
        ("openai_resp", "gpt-6-astra", true),
        ("openai_resp", "gpt-7.2-astra", true),
        ("openai_resp", "gpt-6-solar", false),
        ("anthropic", "claude-opus-4-8", true),
        ("anthropic", "claude-opus-9-1", true),
        ("anthropic", "claude-opus-9-1-text", false),
        ("anthropic", long_id.as_str(), false),
        ("gemini", "gemini-2.5-pro", true),
        ("gemini", "gemini-2.8-pro", true),
        ("gemini", "gemini-2.8-pro-text", false),
        ("gemini", "gemini-2.10-flash", true),
        ("gemini", "gemini-2.5-preview-flash", false),
    ];
    let mut providers = HashMap::new();
    for (wire, model_id, _) in &rows {
        if !providers.contains_key(wire) {
            // The openai rows ride the default wire: no `wire_protocol` sent.
            let id = if *wire == "openai" {
                create_provider(&api, "Gateway", "sk-test").await
            } else {
                let body = json!({
                    "display_name": format!("{wire} gateway"),
                    "wire_protocol": wire,
                    "base_url": "https://1.1.1.1/v1/",
                    "api_key": "sk-test"
                });
                let created = api.post(PROVIDERS, body).await.is(StatusCode::CREATED);
                created["id"].as_str().unwrap().to_string()
            };
            providers.insert(*wire, id);
        }
        add_model(&api, &providers[wire], model_id).await;
    }

    let body = models(&api).await;
    for (wire, model_id, supports_images) in rows {
        let genai = format!("{wire}::{model_id}");
        let got = &listed(&body, &genai)["supports_images"];
        assert_eq!(*got, supports_images, "{genai}");
    }
}

/// The pre-LLM gate honours `resolved_key`, not just `api_key_env`, so a
/// custom-provider model never false-halts on an empty BYOK slot.
#[test]
fn pre_llm_gate_passes_for_custom_provider_resolved_key() {
    let custom = ModelOverride {
        endpoint: Some("https://opencode.ai/zen/go/v1/".to_string()),
        resolved_key: Some("sk-go".to_string()),
        ..Default::default()
    };
    let overrides = HashMap::from([("openai::glm-5.1".to_string(), custom)]);
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    assert!(
        check_provider_key_required("openai::glm-5.1", &keys, &overrides).is_none(),
        "custom-provider model must pass the pre-LLM gate on its own key"
    );
}

#[tokio::test]
async fn batch_applies_atomically_unpins_removals_and_names_the_failure() {
    let (api, pool) = Api::authed().await;
    let id = create_provider(&api, "Router", "sk-router").await;
    let batch = format!("{PROVIDERS}/{id}/models/batch");
    let model_ids = |body: &Value| -> Vec<String> {
        body["providers"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["model_id"].as_str().unwrap().to_string())
            .collect()
    };

    api.post(&batch, json!({"add": ["a", "b"]})).await.ok();
    let providers = api.get(PROVIDERS).await.ok();
    assert_eq!(model_ids(&providers), ["a", "b"]);
    assert_eq!(providers["providers"][0]["models"][0]["display_label"], "a");

    db::set_setting(&pool, "tier_cheap", "openai::b")
        .await
        .unwrap();
    let body = json!({"add": ["c"], "remove": ["b"]});
    api.post(&batch, body).await.ok();
    assert_ne!(
        db::get_setting(&pool, "tier_cheap").await.unwrap(),
        Some("openai::b".to_string()),
        "removal unpins like DELETE /custom-models"
    );

    let conflict = api.post(&batch, json!({"add": ["d", "c"]})).await;
    let body = conflict.is(StatusCode::CONFLICT);
    assert!(body.to_string().contains("c:"), "{body}");
    let missing = api.post(&batch, json!({"remove": ["zzz"]})).await;
    missing.is(StatusCode::NOT_FOUND);
    for bad in [
        json!({"add": ["x::y"]}),
        json!({"add": ["e"], "remove": ["e"]}),
        json!({"add": [" "]}),
    ] {
        api.post(&batch, bad).await.is(StatusCode::BAD_REQUEST);
    }
    let providers = api.get(PROVIDERS).await.ok();
    assert_eq!(
        model_ids(&providers),
        ["a", "c"],
        "failed batches change nothing"
    );

    let uri = format!("{PROVIDERS}/missing/models/batch");
    let reply = api.post(&uri, json!({"add": ["a"]})).await;
    reply.is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_carries_recorded_discovery_and_delete_drops_it() {
    let (api, pool) = Api::authed().await;
    let id = create_provider(&api, "Router", "sk-router").await;
    let providers = api.get(PROVIDERS).await.ok();
    assert!(providers["providers"][0].get("discovery").is_none());

    let meta = DiscoveryMeta {
        discovered_at: 42,
        models: vec!["x".into(), "z".into()],
        new_models: vec!["z".into()],
        seen: vec!["x".into(), "y".into(), "z".into()],
        input_modalities: Default::default(),
        base_url: None,
    };
    db::set_custom_discovery(&pool, &id, &meta).await.unwrap();
    let providers = api.get(PROVIDERS).await.ok();
    assert_eq!(
        providers["providers"][0]["discovery"],
        json!({"discovered_at": 42, "models": ["x", "z"], "new_models": ["z"], "retired": ["y"]})
    );

    let uri = format!("{PROVIDERS}/missing/discover");
    api.post(&uri, json!({})).await.is(StatusCode::NOT_FOUND);
    let uri = format!("{PROVIDERS}/{id}");
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    assert!(db::get_custom_discovery(&pool, &id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn get_models_supports_images_follows_reported_modalities() {
    let (api, pool) = Api::authed().await;
    let id = create_provider(&api, "Router", "sk-router").await;
    let reported = Modalities::from_names::<&str>;
    let meta = |base_url: &str| DiscoveryMeta {
        discovered_at: 1,
        models: vec!["vendor/vision".into(), "vendor/text".into()],
        new_models: Vec::new(),
        seen: Vec::new(),
        input_modalities: [
            ("vendor/vision".to_string(), reported(&["text", "image"])),
            ("vendor/text".to_string(), reported(&["text"])),
        ]
        .into(),
        base_url: Some(base_url.to_string()),
    };
    db::set_custom_discovery(&pool, &id, &meta("https://1.1.1.1/v1/"))
        .await
        .unwrap();
    for model_id in ["vendor/vision", "vendor/text", "vendor/unlisted"] {
        add_model(&api, &id, model_id).await;
    }
    let body = models(&api).await;
    let supports = |body: &Value, genai: &str| listed(body, genai)["supports_images"].clone();
    assert_eq!(supports(&body, "openai::vendor/vision"), true);
    assert_eq!(supports(&body, "openai::vendor/text"), false);
    assert_eq!(supports(&body, "openai::vendor/unlisted"), false);

    db::set_custom_discovery(&pool, &id, &meta("https://8.8.8.8/v1/"))
        .await
        .unwrap();
    let body = json!({"model_id": "vendor/rebuild", "display_label": "r"});
    let uri = format!("{PROVIDERS}/{id}/models");
    api.post(&uri, body).await.is(StatusCode::CREATED);
    assert_eq!(
        supports(&models(&api).await, "openai::vendor/vision"),
        false,
        "a report from another base_url is ignored"
    );
}

#[tokio::test]
async fn modality_overrides_round_trip_and_beat_discovery() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let id = create_provider(&api, "SubQ", "sk-subq").await;
    let meta = DiscoveryMeta {
        discovered_at: 1,
        models: vec!["subq-savant-1.4".into(), "vendor/vision".into()],
        input_modalities: [(
            "vendor/vision".to_string(),
            Modalities::from_names(&["text", "image"]),
        )]
        .into(),
        base_url: Some("https://1.1.1.1/v1/".into()),
        ..Default::default()
    };
    db::set_custom_discovery(&pool, &id, &meta).await.unwrap();
    for model_id in ["subq-savant-1.4", "vendor/vision"] {
        add_model(&api, &id, model_id).await;
    }
    let savant = "openai::subq-savant-1.4";
    let body = models(&api).await;
    assert_eq!(
        listed(&body, savant)["input_modalities"],
        json!({
            "image": {"enabled": false, "source": "builtin"},
            "pdf": {"enabled": false, "source": "builtin"},
            "audio": {"enabled": false, "source": "builtin"},
        })
    );
    assert_eq!(
        listed(&body, "openai::vendor/vision")["input_modalities"]["image"],
        json!({"enabled": true, "source": "discovered"})
    );

    let mut rx = events_tx.subscribe();
    let body = json!({"model": savant, "image": true, "pdf": true, "audio": null});
    let echoed = api.put(MODALITIES, body).await.ok();
    assert_eq!(echoed["supports_images"], true);
    assert_eq!(
        echoed["input_modalities"]["pdf"],
        json!({"enabled": true, "source": "override"})
    );
    assert!(
        saw_models_updated(&mut rx),
        "an override edit emits models.updated"
    );
    let body = json!({"model": "openai::vendor/vision", "image": false});
    api.put(MODALITIES, body).await.ok();

    let body = models(&api).await;
    assert_eq!(listed(&body, savant)["supports_images"], true);
    assert_eq!(
        listed(&body, savant)["input_modalities"]["audio"],
        json!({"enabled": false, "source": "builtin"})
    );
    assert_eq!(
        listed(&body, "openai::vendor/vision")["input_modalities"]["image"],
        json!({"enabled": false, "source": "override"})
    );
    let stored = db::get_modality_overrides(&pool).await.unwrap();
    assert_eq!(stored[savant].image, Some(true));
    let config = saturn::config::Config::default();
    let map = saturn::config::ModelOverridesMap::new();
    let media = saturn::config::MediaInputs::load(&pool, &config)
        .await
        .unwrap();
    let target = media.target(&map, savant);
    assert!(target.reported.is_unset(), "SubQ's listing reports nothing");
    assert!(saturn::media_capabilities::supports_native(
        target,
        "image/png"
    ));
    assert!(saturn::media_capabilities::supports_native(
        target,
        "application/pdf"
    ));

    api.put(MODALITIES, json!({"model": savant})).await.ok();
    assert!(!db::get_modality_overrides(&pool)
        .await
        .unwrap()
        .contains_key(savant));
    let media = saturn::config::MediaInputs::load(&pool, &config)
        .await
        .unwrap();
    assert!(
        !saturn::media_capabilities::supports_native(media.target(&map, savant), "image/png"),
        "back to automatic: the file is referenced"
    );
    for (body, status) in [
        (
            json!({"model": savant, "image": true, "colour": "red"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"model": "claude-opus-4-8", "audio": true}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"model": "openai::nope", "image": true}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let label = body.to_string();
        let reply = api.put(MODALITIES, body).await;
        assert_eq!(reply.status, status, "{label}: {}", reply.text);
    }
}

#[tokio::test]
async fn legacy_selfhost_settings_do_not_restore_claude_account_routes() {
    let config = saturn::config::Config {
        selfhost: serde_json::from_value(json!({
            "claude_oauth": true, "codex_oauth": true
        }))
        .unwrap(),
        ..Default::default()
    };
    let (app, _pool) = test_app_with_config(config).await;
    let api = Api::login(&app, "operator").await;
    api.get("/api/v1/auth/codex/status").await.ok();
    let claude = api.get("/api/v1/auth/claude/status").await;
    claude.is(StatusCode::NOT_FOUND);
    for action in ["start", "complete", "refresh-models", "logout"] {
        let uri = format!("/api/v1/auth/claude/{action}");
        let reply = api.post(&uri, json!({})).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
}
