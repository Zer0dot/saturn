//! Settable tier defaults — DB-overlaid `[tiers]` settings.
//!
//! Locks the contract: partial POST updates persist to DB + in-memory
//! RwLock; DELETE reverts to config defaults (not allowed on /default);
//! unknown alias/tier → 400; SSE emits per-tier deltas (`model: null` on
//! revert); loader falls back to config defaults for missing/unresolvable data.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::events::SystemEvent;
use tower::ServiceExt;

const SETTINGS_TIER_MODELS: &str = "/api/v1/settings/tier-models";
const SETTINGS_DEFAULT: &str = "/api/v1/settings/models/default";

async fn post_json(
    app: axum::Router,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.oneshot(crate::common::json_req(Method::POST, uri, cookie, &body))
        .await
        .unwrap()
}

async fn get_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::get_req(uri, cookie))
        .await
        .unwrap()
}

async fn delete_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
    app.oneshot(crate::common::req(Method::DELETE, uri, cookie))
        .await
        .unwrap()
}

#[tokio::test]
async fn get_tier_models_returns_compile_defaults_when_unset() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = get_uri(app, SETTINGS_TIER_MODELS, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    // Compile defaults from saturn.toml (concrete ids, no aliases).
    assert_eq!(body["cheap"], "claude-haiku-4-5");
    assert_eq!(body["normal"], "kimi-k2.6");
    assert_eq!(body["powerful"], "claude-opus-4-8");
}

#[tokio::test]
async fn post_tier_models_persists_partial_update() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-haiku-4-5"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(body["cheap"], "claude-haiku-4-5"); // compile default
    assert_eq!(body["normal"], "claude-haiku-4-5"); // just-POSTed value
    assert_eq!(body["powerful"], "claude-opus-4-8"); // compile default
}

#[tokio::test]
async fn post_tier_models_rejects_unknown_alias() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "totally-fake-alias"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "unknown_model");

    // GET unchanged (no partial write).
    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(body["normal"], "kimi-k2.6");
}

#[tokio::test]
async fn post_tier_models_rejects_empty_body() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(app, SETTINGS_TIER_MODELS, &cookie, serde_json::json!({})).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "empty_body");
}

#[tokio::test]
async fn post_tier_models_accepts_namespaced_genai_model() {
    // Raw `adapter::model` strings pass — genai passthrough validation.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "openai::gpt-4o"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(body["normal"], "openai::gpt-4o");
}

#[tokio::test]
async fn post_tier_models_keeps_legacy_deepseek_flash_pins() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for model in ["deepseek-v4-flash", "deepseek::deepseek-v4-flash"] {
        let resp = post_json(
            app.clone(),
            SETTINGS_TIER_MODELS,
            &cookie,
            serde_json::json!({"normal": model}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT, "pin `{model}`");
        let body: serde_json::Value =
            crate::common::body_json(get_uri(app.clone(), SETTINGS_TIER_MODELS, &cookie).await)
                .await;
        assert_eq!(body["normal"], model);
    }
}

#[tokio::test]
async fn post_tier_models_accepts_pinned_concrete_version() {
    // Bare concrete model version (no `::`, not a tier alias) must still
    // validate — regression guard for the registry-driven validator.
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"powerful": "claude-opus-4-7"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(body["powerful"], "claude-opus-4-7");
}

#[tokio::test]
async fn delete_tier_model_reverts_to_default() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-haiku-4-5"}),
    )
    .await;
    let resp = delete_uri(
        app.clone(),
        &format!("{}/normal", SETTINGS_TIER_MODELS),
        &cookie,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(
        body["normal"], "kimi-k2.6",
        "DELETE must revert to compile default"
    );
}

#[tokio::test]
async fn delete_tier_model_idempotent_when_not_overridden() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = delete_uri(app, &format!("{}/cheap", SETTINGS_TIER_MODELS), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn delete_tier_model_unknown_tier_returns_404() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = delete_uri(app, &format!("{}/spicy", SETTINGS_TIER_MODELS), &cookie).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "unknown_tier");
}

#[tokio::test]
async fn get_default_tier_returns_compile_default_when_unset() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = get_uri(app, SETTINGS_DEFAULT, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(
        body["tier"], "normal",
        "default_model compile-default is 'normal'"
    );
}

#[tokio::test]
async fn post_default_tier_persists() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "powerful"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_DEFAULT, &cookie).await).await;
    assert_eq!(body["tier"], "powerful");
}

#[tokio::test]
async fn post_default_tier_rejects_invalid_value() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app,
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "spicy"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "invalid_tier");
}

#[tokio::test]
async fn post_tier_models_emits_per_tier_sse_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-tier-tester")
        .await
        .unwrap();

    let _ = post_json(
        app,
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-haiku-4-5", "powerful": "claude-opus-4-8"}),
    )
    .await;

    let mut seen_normal = false;
    let mut seen_powerful = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsTierModelsUpdated {
            tier,
            model,
            set_by_user_id,
        } = event
        {
            assert!(!set_by_user_id.is_empty());
            if tier == "normal" {
                assert_eq!(model.as_deref(), Some("claude-haiku-4-5"));
                seen_normal = true;
            } else if tier == "powerful" {
                assert_eq!(model.as_deref(), Some("claude-opus-4-8"));
                seen_powerful = true;
            }
        }
    }
    assert!(
        seen_normal,
        "expected SettingsTierModelsUpdated for 'normal'"
    );
    assert!(
        seen_powerful,
        "expected SettingsTierModelsUpdated for 'powerful'"
    );
}

#[tokio::test]
async fn delete_tier_model_emits_sse_event_with_null_model() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-delete-tester")
        .await
        .unwrap();

    let _ = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "claude-haiku-4-5"}),
    )
    .await;
    // Drain post events.
    while rx.try_recv().is_ok() {}

    let _ = delete_uri(app, &format!("{}/normal", SETTINGS_TIER_MODELS), &cookie).await;

    let mut saw_revert = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsTierModelsUpdated { tier, model, .. } = event {
            if tier == "normal" {
                assert!(
                    model.is_none(),
                    "DELETE must emit model: null, got {:?}",
                    model
                );
                saw_revert = true;
            }
        }
    }
    assert!(
        saw_revert,
        "expected SettingsTierModelsUpdated{{model:None}} after DELETE"
    );
}

#[tokio::test]
async fn post_default_tier_emits_sse_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-default-tester")
        .await
        .unwrap();

    let _ = post_json(
        app,
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "powerful"}),
    )
    .await;

    let mut saw_event = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsDefaultTierUpdated {
            tier,
            set_by_user_id,
        } = event
        {
            assert_eq!(tier, "powerful");
            assert!(!set_by_user_id.is_empty());
            saw_event = true;
        }
    }
    assert!(saw_event, "expected SettingsDefaultTierUpdated event");
}

#[tokio::test]
async fn settings_endpoints_require_session() {
    let (app, _pool) = crate::common::test_app().await;
    // All five routes without a cookie → 401.
    let cases = vec![
        (Method::GET, SETTINGS_TIER_MODELS.to_string()),
        (Method::POST, SETTINGS_TIER_MODELS.to_string()),
        (Method::DELETE, format!("{}/normal", SETTINGS_TIER_MODELS)),
        (Method::GET, SETTINGS_DEFAULT.to_string()),
        (Method::POST, SETTINGS_DEFAULT.to_string()),
    ];
    for (method, uri) in cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{} {} must require session",
            method,
            uri
        );
    }
}

#[tokio::test]
async fn get_tier_settings_falls_back_for_missing_keys() {
    // Only tier_cheap set in DB; loader must fill the rest from compile defaults.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::TIER_KEY_CHEAP, "claude-haiku-4-5")
        .await
        .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .unwrap();
    assert_eq!(tiers.cheap_alias, "claude-haiku-4-5");
    assert_eq!(tiers.normal_alias, "kimi-k2.6"); // compile default
    assert_eq!(tiers.powerful_alias, "claude-opus-4-8"); // compile default
    assert_eq!(tiers.default_tier, "normal"); // compile default
}

#[tokio::test]
async fn get_tier_settings_falls_back_for_unresolvable_alias() {
    // Stored alias unresolvable (its `[models.*]` entry is gone) → loader
    // WARNs and falls back to compile default.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(
        &pool,
        saturn::db::TIER_KEY_NORMAL,
        "ghost-alias-no-longer-exists",
    )
    .await
    .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .unwrap();
    assert_eq!(
        tiers.normal_alias, "kimi-k2.6",
        "unresolvable stored alias must fall back to compile default"
    );
}

#[tokio::test]
async fn get_tier_settings_falls_back_for_invalid_default_tier() {
    // Invalid default_tier in DB → loader WARNs, falls back to compile default.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::TIER_KEY_DEFAULT, "spicy")
        .await
        .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .unwrap();
    assert_eq!(
        tiers.default_tier, "normal",
        "invalid stored default_tier must fall back to compile default"
    );
}

#[tokio::test]
async fn default_tier_routing_selects_correct_resolved_model() {
    // default_tier=powerful + tier_powerful=claude-haiku-4-5 → default_model must resolve
    // to haiku's concrete id; dispatcher relies on this when agent.model=None.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"powerful": "claude-haiku-4-5"}),
    )
    .await;
    let _ = post_json(
        app,
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "powerful"}),
    )
    .await;

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .unwrap();
    assert_eq!(tiers.default_tier, "powerful");
    assert_eq!(tiers.powerful_alias, "claude-haiku-4-5");
    assert_eq!(tiers.powerful, "claude-haiku-4-5"); // haiku resolves to a bare genai name
    assert_eq!(
        tiers.default_model, "claude-haiku-4-5",
        "default_model must mirror the selected tier's resolved value"
    );
    // Direct resolver round-trip lock.
    assert_eq!(tiers.resolve(None).unwrap(), "claude-haiku-4-5");
}

#[test]
fn tier_compile_defaults_resolve_to_three_distinct_models() {
    // Locks: cheap/normal/powerful compile defaults must each be valid and
    // resolve to distinct genai models — else the tier system is degenerate.
    let cfg = saturn::config::Config::default();
    let cheap = cfg.tiers.cheap.clone();
    let normal = cfg.tiers.normal.clone();
    let powerful = cfg.tiers.powerful.clone();

    assert!(
        cfg.is_valid_model_value(&cheap),
        "cheap default {cheap:?} must be a valid model"
    );
    assert!(
        cfg.is_valid_model_value(&normal),
        "normal default {normal:?} must be a valid model"
    );
    assert!(
        cfg.is_valid_model_value(&powerful),
        "powerful default {powerful:?} must be a valid model"
    );

    let r_cheap = cfg.resolve_model(&cheap);
    let r_normal = cfg.resolve_model(&normal);
    let r_powerful = cfg.resolve_model(&powerful);

    assert_ne!(
        r_cheap, r_normal,
        "cheap and normal tiers must resolve to distinct models"
    );
    assert_ne!(
        r_normal, r_powerful,
        "normal and powerful tiers must resolve to distinct models"
    );
    assert_ne!(
        r_cheap, r_powerful,
        "cheap and powerful tiers must resolve to distinct models"
    );
}
