//! `GET /api/v1/models` — model discovery contract tests.
//!
//! Locks: built-ins only (concrete ids; operator `[models.*]` invisible);
//! `dispatchable` flips with BYOK keys; response shape
//! `{id, genai_name, provider, label, dispatchable}`; ordering matches
//! `BUILTIN_MODELS`; `models.updated` SSE fires on BYOK writes only
//! (not tier-settings); `BUILTIN_MODELS` is the single source of truth.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::{Config, ModelConfig, BUILTIN_MODELS};
use saturn::events::SystemEvent;
use saturn::provider_keys::ProviderName;
use tower::ServiceExt;

const GET_MODELS: &str = "/api/v1/models";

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

/// Finds an entry by `id` — containment-based so new pinned rows don't break tests.
fn entry<'a>(models: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
    models
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("no model entry with id `{id}`"))
}

#[tokio::test]
async fn future_discovered_family_has_picker_hint_without_exposing_operator_alias() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"id":"claude-opus-11-3","display_name":"Future Opus"},
                {"id":"claude-opus-11-3-text","display_name":"Text Variant"},
            ], "has_more":false, "last_id":"claude-opus-11-3-text"
        })))
        .mount(&server)
        .await;
    let discovered = saturn::model_discovery::fetch_anthropic_models(&server.uri(), "fake-key")
        .await
        .unwrap();
    let mut cfg = crate::common::test_config();
    cfg.models.insert(
        "future-opus".into(),
        ModelConfig {
            adapter: "anthropic".into(),
            model_name: "claude-opus-9-1".into(),
            endpoint: Some(server.uri()),
            api_key_env: Some("FAKE_LOCAL_KEY".into()),
            byok_provider: None,
        },
    );
    let resolved = cfg.resolve_model("future-opus");
    assert_eq!(resolved, "anthropic::claude-opus-9-1");
    assert!(saturn::media_capabilities::supports_native(
        &resolved,
        "application/pdf"
    ));
    let (app, state) = crate::common::test_app_with_config_and_state(cfg).await;
    *state.discovered_models.write().unwrap() = discovered;
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Anthropic, "fake-key".into());
    let cookie = crate::common::make_test_cookie(&app, "future-opus-picker")
        .await
        .unwrap();
    let created = post(
        app.clone(),
        "/api/v1/agents",
        &cookie,
        serde_json::json!({"title":"Configured future Opus","model":"future-opus"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let body = crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let rows = body["models"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|m| m["id"] == id).unwrap();
    let future = row("claude-opus-11-3");
    assert_eq!(future["source"], "discovered");
    assert_eq!(future["dispatchable"], true);
    assert_eq!(future["supports_images"], true);
    assert_eq!(row("claude-opus-11-3-text")["supports_images"], false);
    assert!(!rows.iter().any(|m| m["id"] == "future-opus"));
}

#[tokio::test]
async fn configured_constellation_alias_uses_responses_wire_without_picker_alias() {
    let mut cfg = crate::common::test_config();
    cfg.models.insert(
        "future-sol".into(),
        ModelConfig {
            adapter: "openai_resp".into(),
            model_name: "gpt-6-sol".into(),
            endpoint: Some("http://127.0.0.1:1/".into()),
            api_key_env: Some("FAKE_LOCAL_KEY".into()),
            byok_provider: None,
        },
    );
    let resolved = cfg.resolve_model("future-sol");
    assert_eq!(resolved, "openai_resp::gpt-6-sol");
    assert!(saturn::media_capabilities::supports_native(
        &resolved,
        "application/pdf"
    ));
    let (app, _state) = crate::common::test_app_with_config_and_state(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "future-sol-picker")
        .await
        .unwrap();
    let created = post(
        app.clone(),
        "/api/v1/agents",
        &cookie,
        serde_json::json!({"title":"Configured future Sol","model":"future-sol"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let body = crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    assert!(!body["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "future-sol"));
}

#[tokio::test]
async fn get_models_lists_builtins_with_dispatchable_false_when_no_keys() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = get(app, GET_MODELS, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    let models = body["models"]
        .as_array()
        .expect("response must carry `models` array");

    // One entry per BUILTIN_MODELS row (custom models add more, but none here).
    assert_eq!(models.len(), BUILTIN_MODELS.len());

    // No floating aliases in the catalog — every id is provider-recognized.
    for gone in ["haiku", "sonnet", "opus", "kimi"] {
        assert!(
            !models.iter().any(|m| m["id"] == gone),
            "removed alias `{gone}` must not be listed"
        );
    }
    assert!(
        models.iter().all(|m| m.get("is_alias").is_none()),
        "is_alias left the wire contract"
    );

    let haiku = entry(models, "claude-haiku-4-5");
    assert_eq!(haiku["genai_name"], "claude-haiku-4-5");
    assert_eq!(haiku["provider"], "anthropic");
    assert_eq!(haiku["dispatchable"], false);

    // Old+new opus both surface for explicit picks.
    let opus_old = entry(models, "claude-opus-4-7");
    assert_eq!(opus_old["genai_name"], "claude-opus-4-7");
    let opus_new = entry(models, "claude-opus-4-8");
    assert_eq!(opus_new["genai_name"], "claude-opus-4-8");

    let kimi = entry(models, "kimi-k2.6");
    assert_eq!(kimi["genai_name"], "openai::kimi-k2.6");
    assert_eq!(kimi["provider"], "moonshot");

    let kimi_k3 = entry(models, "kimi-k3");
    assert_eq!(kimi_k3["genai_name"], "openai::kimi-k3");
    assert_eq!(kimi_k3["provider"], "moonshot");
    assert_eq!(kimi_k3["tier_hint"], "powerful");

    let kimi_27 = entry(models, "kimi-k2.7-code");
    assert_eq!(kimi_27["genai_name"], "openai::kimi-k2.7-code");
    assert_eq!(kimi_27["provider"], "moonshot");
}

#[tokio::test]
async fn get_models_marks_anthropic_built_ins_dispatchable_when_anthropic_key_set() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "anthropic", "value": "sk-ant-test"}),
    )
    .await;

    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    // Every Anthropic entry is dispatchable, Moonshot stays false;
    // provider-keyed (not index-keyed) so appends don't break this.
    for m in models {
        let expected = m["provider"] == "anthropic";
        assert_eq!(
            m["dispatchable"], expected,
            "entry {} dispatchable mismatch",
            m["id"]
        );
    }
}

#[tokio::test]
async fn get_models_marks_kimi_dispatchable_when_moonshot_key_set() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "moonshot", "value": "sk-moonshot-test"}),
    )
    .await;

    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    for m in models {
        let expected = m["provider"] == "moonshot";
        assert_eq!(
            m["dispatchable"], expected,
            "entry {} dispatchable mismatch",
            m["id"]
        );
    }
}

#[tokio::test]
async fn get_models_lists_deepseek_built_ins() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();

    let flash = entry(models, "deepseek-flash");
    assert_eq!(flash["genai_name"], "deepseek::deepseek-flash");
    assert_eq!(flash["provider"], "deepseek");
    assert_eq!(flash["group"], "DeepSeek");
    assert_eq!(flash["source"], "builtin");
    assert_eq!(flash["tier_hint"], "cheap");

    let legacy_flash = entry(models, "deepseek-v4-flash");
    assert_eq!(legacy_flash["genai_name"], "deepseek::deepseek-v4-flash");
    assert_eq!(legacy_flash["label"], "DeepSeek V4 Flash");
    assert_eq!(legacy_flash["tier_hint"], "cheap");

    let pro = entry(models, "deepseek-v4-pro");
    assert_eq!(pro["genai_name"], "deepseek::deepseek-v4-pro");
    assert_eq!(pro["provider"], "deepseek");
    assert_eq!(pro["tier_hint"], "powerful");
}

#[tokio::test]
async fn get_models_reports_supports_images_per_model() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();

    assert_eq!(entry(models, "deepseek-flash")["supports_images"], true);
    assert_eq!(entry(models, "deepseek-v4-flash")["supports_images"], false);
    assert_eq!(entry(models, "deepseek-v4-pro")["supports_images"], false);
    assert_eq!(entry(models, "claude-opus-4-8")["supports_images"], true);
    assert_eq!(entry(models, "kimi-k3")["supports_images"], true);
    assert_eq!(entry(models, "gemini-3.7-flash")["supports_images"], true);
}

#[tokio::test]
async fn get_models_marks_deepseek_dispatchable_when_deepseek_key_set() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "deepseek", "value": "sk-deepseek-test"}),
    )
    .await;

    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    // Without this the provider-keyed loop below passes on an empty set.
    assert!(models.iter().any(|m| m["provider"] == "deepseek"));
    for m in models {
        let expected = m["provider"] == "deepseek";
        assert_eq!(
            m["dispatchable"], expected,
            "entry {} dispatchable mismatch",
            m["id"]
        );
    }
}

#[tokio::test]
async fn get_models_ignores_operator_alias_in_saturn_toml() {
    // Scope lock: operator [models.X] entries MUST NOT surface here — still
    // reachable via CLI flag / direct POST /agents, just not the dropdown.
    let mut cfg = Config::default();
    cfg.models.insert(
        "togetherllama".to_string(),
        ModelConfig {
            adapter: "openai".to_string(),
            model_name: "llama-3.3-70b".to_string(),
            endpoint: Some("https://api.together.xyz/v1/".to_string()),
            api_key_env: Some("TOGETHER_API_KEY".to_string()),
            byok_provider: None,
        },
    );
    let (app, _pool) = crate::common::test_app_with_config(cfg).await;
    let cookie = crate::common::make_test_cookie(&app, "scope-test-user")
        .await
        .unwrap();

    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    assert_eq!(
        models.len(),
        BUILTIN_MODELS.len(),
        "operator aliases must not extend the built-in list"
    );
    let ids: Vec<&str> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(
        !ids.contains(&"togetherllama"),
        "togetherllama leaked into response: {:?}",
        ids
    );
}

#[tokio::test]
async fn get_models_response_shape_is_stable() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let models = body["models"].as_array().unwrap();
    let known_providers: std::collections::HashSet<&'static str> =
        ProviderName::all().iter().map(|p| p.as_str()).collect();

    for entry in models {
        assert!(entry["id"].is_string() && !entry["id"].as_str().unwrap().is_empty());
        assert!(
            entry["genai_name"].is_string() && !entry["genai_name"].as_str().unwrap().is_empty()
        );
        assert!(entry["label"].is_string() && !entry["label"].as_str().unwrap().is_empty());
        assert!(entry["dispatchable"].is_boolean());
        assert!(entry["supports_images"].is_boolean());
        let provider = entry["provider"].as_str().expect("provider must be string");
        assert!(
            known_providers.contains(provider),
            "provider `{}` is not a known ProviderName::as_str() value",
            provider
        );
    }
}

#[tokio::test]
async fn get_models_orders_built_ins_in_stable_declaration_order() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body: serde_json::Value =
        crate::common::body_json(get(app, GET_MODELS, &cookie).await).await;
    let response_ids: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    let expected_ids: Vec<&'static str> = BUILTIN_MODELS.iter().map(|m| m.id).collect();
    assert_eq!(response_ids, expected_ids);
}

#[tokio::test]
async fn get_models_requires_session() {
    let (app, _pool) = crate::common::test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(GET_MODELS)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn post_provider_key_emits_models_updated_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-models-updated")
        .await
        .unwrap();

    let _ = post(
        app,
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "anthropic", "value": "sk-test"}),
    )
    .await;

    let mut saw = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::ModelsUpdated { provider } = event {
            assert_eq!(provider, "anthropic");
            saw = true;
        }
    }
    assert!(saw, "POST /provider-keys must emit ModelsUpdated");
}

#[tokio::test]
async fn delete_provider_key_emits_models_updated_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-models-delete")
        .await
        .unwrap();

    let _ = post(
        app.clone(),
        "/api/v1/provider-keys",
        &cookie,
        serde_json::json!({"provider": "moonshot", "value": "sk-test"}),
    )
    .await;
    // Drain POST-side events.
    while rx.try_recv().is_ok() {}

    let _ = delete(app, "/api/v1/provider-keys/moonshot", &cookie).await;

    let mut saw = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::ModelsUpdated { provider } = event {
            assert_eq!(provider, "moonshot");
            saw = true;
        }
    }
    assert!(saw, "DELETE /provider-keys must emit ModelsUpdated");
}

#[tokio::test]
async fn models_updated_does_not_fire_on_tier_settings_write() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-no-models-on-tier-write")
        .await
        .unwrap();

    let _ = post(
        app,
        "/api/v1/settings/tier-models",
        &cookie,
        serde_json::json!({"normal": "haiku"}),
    )
    .await;

    let mut saw_models_updated = false;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, SystemEvent::ModelsUpdated { .. }) {
            saw_models_updated = true;
        }
    }
    assert!(
        !saw_models_updated,
        "tier-settings writes must NOT trigger ModelsUpdated (model list didn't change)"
    );
}

#[test]
fn builtin_models_and_resolve_model_share_one_table() {
    // resolve_model must return BUILTIN_MODELS[X].genai_name for every
    // alias — catches the inline match drifting from the const.
    let cfg = Config::default();
    for entry in BUILTIN_MODELS {
        let resolved = cfg.resolve_model(entry.id);
        assert_eq!(
            resolved, entry.genai_name,
            "resolve_model({}) returned {} but BUILTIN_MODELS says {}",
            entry.id, resolved, entry.genai_name
        );
    }
}

#[test]
fn builtin_models_kimi_entry_drives_builtin_modelconfig() {
    // kimi-k3's BUILTIN_MODELS entry must materialize into the same ModelConfig
    // merged_models serves the resolver — catches drift between the sources.
    let cfg = Config::default();
    let merged = cfg.merged_models();
    let kimi_mc = merged
        .get("kimi-k3")
        .expect("kimi-k3 must be in merged_models");

    let kimi_builtin = BUILTIN_MODELS
        .iter()
        .find(|m| m.id == "kimi-k3")
        .expect("kimi-k3 must be in BUILTIN_MODELS");

    assert_eq!(kimi_mc.adapter, "openai");
    assert_eq!(kimi_mc.model_name, "kimi-k3");
    assert_eq!(
        kimi_mc.endpoint.as_deref(),
        kimi_builtin.endpoint,
        "endpoint must match between BUILTIN_MODELS and materialized ModelConfig"
    );
    assert_eq!(kimi_mc.byok_provider, Some(kimi_builtin.provider));
    assert_eq!(kimi_builtin.provider, ProviderName::Moonshot);
    // The materialized genai name must match the BUILTIN_MODELS entry.
    assert_eq!(
        format!("{}::{}", kimi_mc.adapter, kimi_mc.model_name),
        kimi_builtin.genai_name
    );
}
