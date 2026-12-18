//! `/api/v1/custom-providers` + `GET /models` merge: CRUD (key encrypted,
//! never echoed — `has_key` only), custom models in discovery, SSRF base_url
//! validation (IP-literal URLs so it needs no DNS or SSRF test-bypass env),
//! `models.updated` on mutation, and the resolver path where a custom
//! `resolved_key` wins over the adapter-derived BYOK slot.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::{resolve_byok_auth, ModelOverride};
use saturn::events::SystemEvent;
use saturn::executor::check_provider_key_required;
use saturn::provider_keys::{ProviderKeys, ProviderName};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tower::ServiceExt;

const PROVIDERS: &str = "/api/v1/custom-providers";

async fn get(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn post(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn delete(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::DELETE)
            .uri(uri)
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

/// Create a provider, returning its id (public IP-literal base URL skips DNS).
async fn create_provider(
    app: &axum::Router,
    cookie: &str,
    display_name: &str,
    key: &str,
) -> String {
    let resp = post(
        app.clone(),
        PROVIDERS,
        cookie,
        serde_json::json!({
            "display_name": display_name,
            "base_url": "https://1.1.1.1/v1/",
            "api_key": key,
        }),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "provider create must 201"
    );
    crate::common::body_json(resp).await["id"]
        .as_str()
        .expect("create returns id")
        .to_string()
}

#[tokio::test]
async fn create_lists_and_never_leaks_key() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "OpenCode Zen", "sk-zen-do-not-leak").await;

    let resp = get(app.clone(), PROVIDERS, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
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
async fn add_model_appears_in_get_models_dispatchable() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "OpenCode Zen", "sk-zen").await;

    let resp = post(
        app.clone(),
        &format!("{PROVIDERS}/{id}/models"),
        &cookie,
        serde_json::json!({ "model_id": "gpt-5.5", "display_label": "GPT-5.5", "tier_hint": "powerful" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = get(app.clone(), "/api/v1/models", &cookie).await;
    let body = crate::common::body_json(resp).await;
    let entry = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["genai_name"] == "openai::gpt-5.5")
        .expect("custom model present in GET /models");
    assert_eq!(entry["id"], "openai::gpt-5.5");
    assert_eq!(entry["source"], "custom");
    assert_eq!(entry["group"], "OpenCode Zen");
    assert_eq!(entry["label"], "GPT-5.5");
    assert_eq!(entry["tier_hint"], "powerful");
    // Provider has a key → dispatchable.
    assert_eq!(entry["dispatchable"], true);
}

#[tokio::test]
async fn get_models_exposes_provider_id_and_splits_same_named_providers() {
    // Two providers share a display_name; each custom entry must carry its own
    // stable provider_id so a client can group rows without merging them.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id_a = create_provider(&app, &cookie, "Gateway", "sk-a").await;
    let id_b = create_provider(&app, &cookie, "Gateway", "sk-b").await;
    assert_ne!(id_a, id_b);

    for (pid, model_id) in [(&id_a, "glm-5.1"), (&id_b, "qwen")] {
        let resp = post(
            app.clone(),
            &format!("{PROVIDERS}/{pid}/models"),
            &cookie,
            serde_json::json!({ "model_id": model_id, "display_label": model_id }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    let models = body["models"].as_array().unwrap();

    let a = models
        .iter()
        .find(|m| m["genai_name"] == "openai::glm-5.1")
        .expect("provider A model present");
    assert_eq!(a["provider_id"], serde_json::json!(id_a));
    assert_eq!(a["group"], "Gateway");

    let b = models
        .iter()
        .find(|m| m["genai_name"] == "openai::qwen")
        .expect("provider B model present");
    assert_eq!(b["provider_id"], serde_json::json!(id_b));

    // Built-ins never carry provider_id (skipped when None).
    let opus = models
        .iter()
        .find(|m| m["id"] == "claude-opus-4-8")
        .unwrap();
    assert!(opus.get("provider_id").is_none());
}

#[tokio::test]
async fn delete_provider_cascades_models_out_of_get_models() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "Zen", "sk-zen").await;
    let resp = post(
        app.clone(),
        &format!("{PROVIDERS}/{id}/models"),
        &cookie,
        serde_json::json!({ "model_id": "gpt-5.5", "display_label": "GPT-5.5" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = delete(app.clone(), &format!("{PROVIDERS}/{id}"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = get(app.clone(), "/api/v1/models", &cookie).await;
    let body = crate::common::body_json(resp).await;
    let has_custom = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["source"] == "custom");
    assert!(
        !has_custom,
        "custom model must cascade-delete with its provider"
    );
}

#[tokio::test]
async fn create_rejects_non_https_and_private_base_urls() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for bad in [
        "http://1.1.1.1/v1/",          // not https
        "https://127.0.0.1/v1/",       // loopback
        "https://10.0.0.1/v1/",        // RFC1918 private
        "https://169.254.169.254/v1/", // link-local (cloud metadata)
    ] {
        let resp = post(
            app.clone(),
            PROVIDERS,
            &cookie,
            serde_json::json!({ "display_name": "x", "base_url": bad, "api_key": "sk" }),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "base_url {bad} must be rejected"
        );
    }
}

#[tokio::test]
async fn add_duplicate_model_returns_409_and_namespace_rejected() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "Zen", "sk-zen").await;
    let url = format!("{PROVIDERS}/{id}/models");

    let ok = post(
        app.clone(),
        &url,
        &cookie,
        serde_json::json!({ "model_id": "gpt-5.5", "display_label": "GPT-5.5" }),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::CREATED);

    let dup = post(
        app.clone(),
        &url,
        &cookie,
        serde_json::json!({ "model_id": "gpt-5.5", "display_label": "again" }),
    )
    .await;
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    let ns = post(
        app.clone(),
        &url,
        &cookie,
        serde_json::json!({ "model_id": "openai::gpt-5.5", "display_label": "bad" }),
    )
    .await;
    assert_eq!(
        ns.status(),
        StatusCode::BAD_REQUEST,
        "model_id with '::' rejected"
    );
}

#[tokio::test]
async fn creating_provider_emits_models_updated() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let mut rx = events_tx.subscribe();

    let resp = post(
        app.clone(),
        PROVIDERS,
        &cookie,
        serde_json::json!({ "display_name": "Zen", "base_url": "https://1.1.1.1/v1/", "api_key": "sk" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    let mut saw = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, SystemEvent::ModelsUpdated { .. }) {
            saw = true;
        }
    }
    assert!(saw, "ModelsUpdated must fire on custom-provider create");
}

#[tokio::test]
async fn list_custom_model_overrides_carries_normalized_endpoint_and_decrypted_key() {
    let pool = crate::common::test_pool().await;
    let ck = crate::common::test_credential_key();
    // base_url stored WITHOUT a trailing slash — load must normalize it.
    let pid = saturn::db::insert_custom_provider(
        &pool,
        &ck,
        "Zen",
        "https://opencode.ai/zen/v1",
        "openai",
        Some("sk-zen-secret"),
    )
    .await
    .unwrap();
    saturn::db::insert_custom_model(&pool, &pid, "gpt-5.5", "GPT-5.5", Some("powerful"))
        .await
        .unwrap();

    let overrides = saturn::db::list_custom_model_overrides(&pool, &ck, true)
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
    let mut overrides: HashMap<String, ModelOverride> = HashMap::new();
    overrides.insert(
        "openai::gpt-5.5".to_string(),
        ModelOverride {
            endpoint: Some("https://opencode.ai/zen/v1/".to_string()),
            api_key_env: None,
            byok_provider: None,
            resolved_key: Some("sk-custom-wins".to_string()),
            deny: false,
            retired: false,
            input_modalities: Default::default(),
        },
    );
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

#[tokio::test]
async fn get_models_follows_known_model_and_declared_wire() {
    // A known image model can use its declared wire format; names that
    // belong to other adapters or unknown models do not inherit media.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let pid = create_provider(&app, &cookie, "Gateway", "sk-a").await;
    for model_id in [
        "deepseek-chat",
        "glm-5.1",
        "gemini-2.5-pro",
        "claude-opus-9-1",
        "gpt-4o",
        "gpt-4o-2024-08-06",
        "gpt-4o-2027-01-01",
        "gpt-4o-search-2027-01-01",
        "gpt-4o-mini",
        "gpt-4o-transcribe",
        "gpt-4o-mini-transcribe",
        "gpt-4o-mini-tts",
        "gpt-4o-mini-tts-2025-12-15",
        "gpt-6-sol",
        "gpt-6-terra",
        "gpt-6-luna",
        "gpt-6-astra",
    ] {
        let resp = post(
            app.clone(),
            &format!("{PROVIDERS}/{pid}/models"),
            &cookie,
            serde_json::json!({ "model_id": model_id, "display_label": model_id }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    for (wire, model_id) in [
        ("gemini", "gemini-2.5-pro"),
        ("anthropic", "claude-opus-4-8"),
        ("openai_resp", "gpt-4o"),
        ("openai_resp", "gpt-4o-mini"),
        ("openai_resp", "gpt-4o-transcribe"),
        ("openai_resp", "gpt-4o-mini-transcribe"),
        ("openai_resp", "gpt-4o-mini-tts"),
        ("openai_resp", "gpt-4o-mini-tts-2025-12-15"),
        ("openai_resp", "gpt-6-sol"),
        ("openai_resp", "gpt-7.2-sol"),
        ("openai_resp", "gpt-6-terra"),
        ("openai_resp", "gpt-7.2-terra"),
        ("openai_resp", "gpt-6-luna"),
        ("openai_resp", "gpt-7.2-luna"),
        ("openai_resp", "gpt-6-astra"),
        ("openai_resp", "gpt-7.2-astra"),
        ("openai_resp", "gpt-6-solar"),
        ("anthropic", "claude-opus-9-1"),
        ("anthropic", "claude-opus-9-1-text"),
        ("gemini", "gemini-2.8-pro"),
        ("gemini", "gemini-2.8-pro-text"),
        ("gemini", "gemini-2.10-flash"),
        ("gemini", "gemini-2.5-preview-flash"),
    ] {
        let resp = post(
            app.clone(),
            PROVIDERS,
            &cookie,
            serde_json::json!({
                "display_name": format!("{wire} gateway"),
                "wire_protocol": wire,
                "base_url": "https://1.1.1.1/v1/",
                "api_key": "sk-test"
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let provider = crate::common::body_json(resp).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let model = post(
            app.clone(),
            &format!("{PROVIDERS}/{provider}/models"),
            &cookie,
            serde_json::json!({"model_id":model_id,"display_label":model_id}),
        )
        .await;
        assert_eq!(model.status(), StatusCode::CREATED);
    }

    let long_id = format!("claude-opus-{}", "9".repeat(513 - "claude-opus-".len()));
    let response = post(
        app.clone(),
        PROVIDERS,
        &cookie,
        serde_json::json!({
            "display_name":"Long model gateway", "wire_protocol":"anthropic",
            "base_url":"https://1.1.1.1/v1/", "api_key":"sk-test"
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let long_provider = crate::common::body_json(response).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let model = post(
        app.clone(),
        &format!("{PROVIDERS}/{long_provider}/models"),
        &cookie,
        serde_json::json!({"model_id":long_id,"display_label":"Long Opus"}),
    )
    .await;
    assert_eq!(model.status(), StatusCode::CREATED);

    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    let row = |genai: &str| {
        models
            .iter()
            .find(|m| m["genai_name"] == genai)
            .unwrap_or_else(|| panic!("{genai} present"))
            .clone()
    };
    assert_eq!(
        row(&format!("anthropic::{long_id}"))["supports_images"],
        false
    );
    assert_eq!(row("openai::deepseek-chat")["supports_images"], false);
    assert_eq!(row("openai::glm-5.1")["supports_images"], false);
    assert_eq!(row("openai::gemini-2.5-pro")["supports_images"], false);
    assert_eq!(row("openai::claude-opus-9-1")["supports_images"], false);
    assert_eq!(row("openai::gpt-4o")["supports_images"], true);
    assert_eq!(row("openai::gpt-4o-2024-08-06")["supports_images"], true);
    assert_eq!(row("openai::gpt-4o-2027-01-01")["supports_images"], true);
    assert_eq!(
        row("openai::gpt-4o-search-2027-01-01")["supports_images"],
        false
    );
    for wire in ["openai", "openai_resp"] {
        assert_eq!(
            row(&format!("{wire}::gpt-4o-mini"))["supports_images"],
            true
        );
        for variant in [
            "gpt-4o-transcribe",
            "gpt-4o-mini-transcribe",
            "gpt-4o-mini-tts",
            "gpt-4o-mini-tts-2025-12-15",
        ] {
            let model = format!("{wire}::{variant}");
            assert_eq!(row(&model)["supports_images"], false, "{model}");
        }
    }
    for suffix in ["sol", "terra", "luna", "astra"] {
        for version in ["6", "7.2"] {
            let model = format!("openai_resp::gpt-{version}-{suffix}");
            assert_eq!(row(&model)["supports_images"], true, "{model}");
        }
    }
    assert_eq!(row("openai_resp::gpt-6-solar")["supports_images"], false);
    assert_eq!(row("openai::gpt-6-sol")["supports_images"], false);
    assert_eq!(row("anthropic::claude-opus-9-1")["supports_images"], true);
    assert_eq!(
        row("anthropic::claude-opus-9-1-text")["supports_images"],
        false
    );
    assert_eq!(row("gemini::gemini-2.8-pro")["supports_images"], true);
    assert_eq!(row("gemini::gemini-2.8-pro-text")["supports_images"], false);
    assert_eq!(row("gemini::gemini-2.10-flash")["supports_images"], true);
    assert_eq!(
        row("gemini::gemini-2.5-preview-flash")["supports_images"],
        false
    );
    for model in [
        "gemini::gemini-2.5-pro",
        "anthropic::claude-opus-4-8",
        "openai_resp::gpt-4o",
    ] {
        assert_eq!(row(model)["supports_images"], true, "{model}");
    }
}

#[test]
fn pre_llm_gate_passes_for_custom_provider_resolved_key() {
    // Pins: gate must honor `resolved_key`, not just `api_key_env` (avoids false-halt).
    let mut overrides: HashMap<String, ModelOverride> = HashMap::new();
    overrides.insert(
        "openai::glm-5.1".to_string(),
        ModelOverride {
            endpoint: Some("https://opencode.ai/zen/go/v1/".to_string()),
            api_key_env: None,
            byok_provider: None,
            resolved_key: Some("sk-go".to_string()),
            deny: false,
            retired: false,
            input_modalities: Default::default(),
        },
    );
    // OpenAI BYOK slot intentionally EMPTY — the gate must still pass.
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    assert!(
        check_provider_key_required("openai::glm-5.1", &keys, &overrides).is_none(),
        "custom-provider model must pass the pre-LLM gate on its own key"
    );
}

#[tokio::test]
async fn batch_applies_atomically_unpins_removals_and_names_the_failure() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "Router", "sk-router").await;
    let batch = format!("{PROVIDERS}/{id}/models/batch");
    let model_ids = |body: serde_json::Value| -> Vec<String> {
        body["providers"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["model_id"].as_str().unwrap().to_string())
            .collect()
    };

    let resp = post(
        app.clone(),
        &batch,
        &cookie,
        serde_json::json!({"add": ["a", "b"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let listed = crate::common::body_json(get(app.clone(), PROVIDERS, &cookie).await).await;
    assert_eq!(model_ids(listed.clone()), ["a", "b"]);
    assert_eq!(listed["providers"][0]["models"][0]["display_label"], "a");

    saturn::db::set_setting(&pool, "tier_cheap", "openai::b")
        .await
        .unwrap();
    let resp = post(
        app.clone(),
        &batch,
        &cookie,
        serde_json::json!({"add": ["c"], "remove": ["b"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_ne!(
        saturn::db::get_setting(&pool, "tier_cheap").await.unwrap(),
        Some("openai::b".to_string()),
        "removal unpins like DELETE /custom-models"
    );

    let resp = post(
        app.clone(),
        &batch,
        &cookie,
        serde_json::json!({"add": ["d", "c"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = crate::common::body_json(resp).await;
    assert!(body.to_string().contains("c:"), "{body}");
    let resp = post(
        app.clone(),
        &batch,
        &cookie,
        serde_json::json!({"remove": ["zzz"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    for bad in [
        serde_json::json!({"add": ["x::y"]}),
        serde_json::json!({"add": ["e"], "remove": ["e"]}),
        serde_json::json!({"add": [" "]}),
    ] {
        let resp = post(app.clone(), &batch, &cookie, bad).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    let listed = crate::common::body_json(get(app.clone(), PROVIDERS, &cookie).await).await;
    assert_eq!(
        model_ids(listed),
        ["a", "c"],
        "failed batches change nothing"
    );

    let resp = post(
        app.clone(),
        &format!("{PROVIDERS}/missing/models/batch"),
        &cookie,
        serde_json::json!({"add": ["a"]}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_carries_recorded_discovery_and_delete_drops_it() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "Router", "sk-router").await;
    let listed = crate::common::body_json(get(app.clone(), PROVIDERS, &cookie).await).await;
    assert!(listed["providers"][0].get("discovery").is_none());

    saturn::db::set_custom_discovery(
        &pool,
        &id,
        &saturn::model_discovery::DiscoveryMeta {
            discovered_at: 42,
            models: vec!["x".into(), "z".into()],
            new_models: vec!["z".into()],
            seen: vec!["x".into(), "y".into(), "z".into()],
            input_modalities: Default::default(),
            base_url: None,
        },
    )
    .await
    .unwrap();
    let listed = crate::common::body_json(get(app.clone(), PROVIDERS, &cookie).await).await;
    assert_eq!(
        listed["providers"][0]["discovery"],
        serde_json::json!({"discovered_at": 42, "models": ["x", "z"], "new_models": ["z"], "retired": ["y"]})
    );

    let resp = post(
        app.clone(),
        &format!("{PROVIDERS}/missing/discover"),
        &cookie,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = delete(app.clone(), &format!("{PROVIDERS}/{id}"), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(saturn::db::get_custom_discovery(&pool, &id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn get_models_supports_images_follows_reported_modalities() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let id = create_provider(&app, &cookie, "Router", "sk-router").await;
    let reported = saturn::media_capabilities::Modalities::from_names::<&str>;
    let meta = |base_url: &str| saturn::model_discovery::DiscoveryMeta {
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
    saturn::db::set_custom_discovery(&pool, &id, &meta("https://1.1.1.1/v1/"))
        .await
        .unwrap();
    for model_id in ["vendor/vision", "vendor/text", "vendor/unlisted"] {
        let resp = post(
            app.clone(),
            &format!("{PROVIDERS}/{id}/models"),
            &cookie,
            serde_json::json!({"model_id": model_id, "display_label": model_id}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    let supports = |body: &serde_json::Value, genai: &str| {
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["genai_name"] == genai)
            .unwrap_or_else(|| panic!("{genai} present"))["supports_images"]
            .clone()
    };
    assert_eq!(supports(&body, "openai::vendor/vision"), true);
    assert_eq!(supports(&body, "openai::vendor/text"), false);
    assert_eq!(supports(&body, "openai::vendor/unlisted"), false);

    saturn::db::set_custom_discovery(&pool, &id, &meta("https://8.8.8.8/v1/"))
        .await
        .unwrap();
    let resp = post(
        app.clone(),
        &format!("{PROVIDERS}/{id}/models"),
        &cookie,
        serde_json::json!({"model_id": "vendor/rebuild", "display_label": "r"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = crate::common::body_json(get(app, "/api/v1/models", &cookie).await).await;
    assert_eq!(
        supports(&body, "openai::vendor/vision"),
        false,
        "a report from another base_url is ignored"
    );
}

async fn put_modalities(
    app: axum::Router,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::PUT)
            .uri("/api/v1/models/input-modalities")
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap()
}

fn listed<'a>(body: &'a serde_json::Value, genai: &str) -> &'a serde_json::Value {
    body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["genai_name"] == genai)
        .unwrap_or_else(|| panic!("{genai} listed"))
}

#[tokio::test]
async fn modality_overrides_round_trip_and_beat_discovery() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let id = create_provider(&app, &cookie, "SubQ", "sk-subq").await;
    saturn::db::set_custom_discovery(
        &pool,
        &id,
        &saturn::model_discovery::DiscoveryMeta {
            discovered_at: 1,
            models: vec!["subq-savant-1.4".into(), "vendor/vision".into()],
            input_modalities: [(
                "vendor/vision".to_string(),
                saturn::media_capabilities::Modalities::from_names(&["text", "image"]),
            )]
            .into(),
            base_url: Some("https://1.1.1.1/v1/".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for model_id in ["subq-savant-1.4", "vendor/vision"] {
        let resp = post(
            app.clone(),
            &format!("{PROVIDERS}/{id}/models"),
            &cookie,
            serde_json::json!({"model_id": model_id, "display_label": model_id}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    let savant = "openai::subq-savant-1.4";
    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    assert_eq!(
        listed(&body, savant)["input_modalities"],
        serde_json::json!({
            "image": {"enabled": false, "source": "builtin"},
            "pdf": {"enabled": false, "source": "builtin"},
            "audio": {"enabled": false, "source": "builtin"},
        })
    );
    assert_eq!(
        listed(&body, "openai::vendor/vision")["input_modalities"]["image"],
        serde_json::json!({"enabled": true, "source": "discovered"})
    );

    let mut rx = events_tx.subscribe();
    let resp = put_modalities(
        app.clone(),
        &cookie,
        serde_json::json!({"model": savant, "image": true, "pdf": true, "audio": null}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let echoed = crate::common::body_json(resp).await;
    assert_eq!(echoed["supports_images"], true);
    assert_eq!(
        echoed["input_modalities"]["pdf"],
        serde_json::json!({"enabled": true, "source": "override"})
    );
    let mut saw = false;
    while let Ok(ev) = rx.try_recv() {
        saw |= matches!(ev, SystemEvent::ModelsUpdated { .. });
    }
    assert!(saw, "an override edit emits models.updated");
    let resp = put_modalities(
        app.clone(),
        &cookie,
        serde_json::json!({"model": "openai::vendor/vision", "image": false}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let body = crate::common::body_json(get(app.clone(), "/api/v1/models", &cookie).await).await;
    assert_eq!(listed(&body, savant)["supports_images"], true);
    assert_eq!(
        listed(&body, savant)["input_modalities"]["audio"],
        serde_json::json!({"enabled": false, "source": "builtin"})
    );
    assert_eq!(
        listed(&body, "openai::vendor/vision")["input_modalities"]["image"],
        serde_json::json!({"enabled": false, "source": "override"})
    );
    let stored = saturn::db::get_modality_overrides(&pool).await.unwrap();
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

    let resp = put_modalities(app.clone(), &cookie, serde_json::json!({"model": savant})).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!saturn::db::get_modality_overrides(&pool)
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
    let resp = put_modalities(
        app.clone(),
        &cookie,
        serde_json::json!({"model": savant, "image": true, "colour": "red"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let resp = put_modalities(
        app.clone(),
        &cookie,
        serde_json::json!({"model": "claude-opus-4-8", "audio": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = put_modalities(
        app.clone(),
        &cookie,
        serde_json::json!({"model": "openai::nope", "image": true}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn legacy_selfhost_settings_do_not_restore_claude_account_routes() {
    let config = saturn::config::Config {
        selfhost: serde_json::from_value(serde_json::json!({
            "claude_oauth": true, "codex_oauth": true
        }))
        .unwrap(),
        ..Default::default()
    };
    let (app, _pool) = crate::common::test_app_with_config(config).await;
    let cookie = crate::common::make_test_cookie(&app, "operator")
        .await
        .unwrap();
    assert_eq!(
        get(app.clone(), "/api/v1/auth/codex/status", &cookie)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        get(app.clone(), "/api/v1/auth/claude/status", &cookie)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for action in ["start", "complete", "refresh-models", "logout"] {
        let uri = format!("/api/v1/auth/claude/{action}");
        let response = post(app.clone(), &uri, &cookie, serde_json::json!({})).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}
