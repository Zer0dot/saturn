//! `GET /api/v1/models` — model discovery endpoint behavioral tests.
//!
//! Locks the spec at `(private notes)`:
//! - Built-ins only (floating tier aliases + pinned versions); operator
//!   `[models.*]` invisible. Assertions are containment-based so appending a
//!   new pinned-version row never breaks them.
//! - `dispatchable` flips per-entry as BYOK keys are set/removed.
//! - Response shape: `{id, genai_name, provider, label, is_alias, dispatchable}`.
//! - Stable ordering matches `BUILTIN_MODELS` declaration order.
//! - `models.updated` SSE fires alongside `provider_key.updated` on BYOK
//!   mutations; does NOT fire on tier-settings writes.
//! - `BUILTIN_MODELS` is the single source-of-truth (no drift with
//!   `resolve_model` or `builtin_models()`).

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

// ---------------------------------------------------------------------------
// Response shape + content
// ---------------------------------------------------------------------------

/// Find a discovery entry by `id`. Containment-based lookup keeps these tests
/// stable as pinned-version rows are appended to `BUILTIN_MODELS`.
fn entry<'a>(models: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
    models
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("no model entry with id `{id}`"))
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

    // Floating tier alias: present, flagged, dispatchable false without a key.
    let haiku = entry(models, "haiku");
    assert_eq!(haiku["genai_name"], "claude-haiku-4-5");
    assert_eq!(haiku["provider"], "anthropic");
    assert_eq!(haiku["is_alias"], true);
    assert_eq!(haiku["dispatchable"], false);

    // Pinned versions: old and new of the same family both surface, flagged
    // as non-aliases so the picker can offer explicit version choices.
    let opus_old = entry(models, "claude-opus-4-7");
    assert_eq!(opus_old["genai_name"], "claude-opus-4-7");
    assert_eq!(opus_old["is_alias"], false);
    let opus_new = entry(models, "claude-opus-4-8");
    assert_eq!(opus_new["genai_name"], "claude-opus-4-8");
    assert_eq!(opus_new["is_alias"], false);

    // Floating `opus` points at the newest pinned version.
    assert_eq!(entry(models, "opus")["genai_name"], "claude-opus-4-8");

    let kimi = entry(models, "kimi");
    assert_eq!(kimi["genai_name"], "openai::kimi-k2.6");
    assert_eq!(kimi["provider"], "moonshot");

    // kimi-k2.7-code is surfaced as a pinnable concrete version; the `kimi`
    // alias above stays on k2.6 (pin-only — the coder doesn't float the alias).
    let kimi_27 = entry(models, "kimi-k2.7-code");
    assert_eq!(kimi_27["genai_name"], "openai::kimi-k2.7-code");
    assert_eq!(kimi_27["provider"], "moonshot");
    assert_eq!(kimi_27["is_alias"], false);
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
    // Every Anthropic entry (alias or pinned) is dispatchable; Moonshot stays
    // false. Provider-keyed rather than index-keyed so appends don't break it.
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
async fn get_models_ignores_operator_alias_in_saturn_toml() {
    // v0 scope lock: operator [models.X] entries from saturn.toml MUST
    // NOT surface in the discovery endpoint. They stay accessible via the
    // CLI flag + direct POST /agents — just not in the visualizer dropdown.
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

// ---------------------------------------------------------------------------
// Auth gate
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// SSE event emission
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Cross-source invariants (BUILTIN_MODELS is single source of truth)
// ---------------------------------------------------------------------------

#[test]
fn builtin_models_and_resolve_model_share_one_table() {
    // resolve_model must return BUILTIN_MODELS[X].genai_name for every
    // built-in alias. If the inline match in resolve_model drifts from
    // the const, this test fails.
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
    // The kimi entry in BUILTIN_MODELS must materialize into the same
    // ModelConfig that the resolver / pre-LLM gate consult via
    // merged_models. Catches drift if someone bumps one source.
    let cfg = Config::default();
    let merged = cfg.merged_models();
    let kimi_mc = merged.get("kimi").expect("kimi must be in merged_models");

    let kimi_builtin = BUILTIN_MODELS
        .iter()
        .find(|m| m.id == "kimi")
        .expect("kimi must be in BUILTIN_MODELS");

    assert_eq!(kimi_mc.adapter, "openai");
    assert_eq!(kimi_mc.model_name, "kimi-k2.6");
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
