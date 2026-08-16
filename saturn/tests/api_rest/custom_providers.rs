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
async fn get_models_marks_custom_deepseek_rows_image_blind() {
    // Custom providers are OpenAI-wire, so a DeepSeek model lands as
    // `openai::deepseek-chat` — the row must still report supports_images false.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let pid = create_provider(&app, &cookie, "Gateway", "sk-a").await;
    for model_id in ["deepseek-chat", "glm-5.1"] {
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
    let row = |genai: &str| {
        models
            .iter()
            .find(|m| m["genai_name"] == genai)
            .unwrap_or_else(|| panic!("{genai} present"))
            .clone()
    };
    assert_eq!(row("openai::deepseek-chat")["supports_images"], false);
    assert_eq!(row("openai::glm-5.1")["supports_images"], true);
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
        },
    );
    // OpenAI BYOK slot intentionally EMPTY — the gate must still pass.
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    assert!(
        check_provider_key_required("openai::glm-5.1", &keys, &overrides).is_none(),
        "custom-provider model must pass the pre-LLM gate on its own key"
    );
}
