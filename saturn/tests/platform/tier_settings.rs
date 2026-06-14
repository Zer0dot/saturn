//! Settable tier defaults — DB-overlaid `[tiers]` settings.
//!
//! Behavioral tests for `GET/POST /api/v1/settings/tier-models`,
//! `DELETE /api/v1/settings/tier-models/{tier}`, and
//! `GET/POST /api/v1/settings/models/default`.
//!
//! Locks the spec at `(private notes)`:
//! - Per-key partial updates persist to DB and update in-memory RwLock.
//! - DELETE reverts to saturn.toml/compile defaults (no DELETE on /default).
//! - Validation: typo aliases → 400 `unknown_model`; bad default-tier → 400.
//! - SSE: per-tier delta shape (`model: null` on revert).
//! - Loader: missing keys + unresolvable aliases fall back to config defaults.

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

async fn get_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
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

async fn delete_uri(app: axum::Router, uri: &str, cookie: &str) -> axum::response::Response {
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
// GET /settings/tier-models — defaults when nothing stored
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_tier_models_returns_compile_defaults_when_unset() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = get_uri(app, SETTINGS_TIER_MODELS, &cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = crate::common::body_json(resp).await;
    // Compile-time defaults: cheap=haiku, normal=kimi, powerful=opus
    // (mirrors saturn.toml so the three tiers route to distinct models).
    assert_eq!(body["cheap"], "haiku");
    assert_eq!(body["normal"], "kimi");
    assert_eq!(body["powerful"], "opus");
}

// ---------------------------------------------------------------------------
// POST /settings/tier-models — sparse partial updates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_tier_models_persists_partial_update() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "haiku"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let body: serde_json::Value =
        crate::common::body_json(get_uri(app, SETTINGS_TIER_MODELS, &cookie).await).await;
    assert_eq!(body["cheap"], "haiku"); // compile default
    assert_eq!(body["normal"], "haiku"); // just-POSTed value
    assert_eq!(body["powerful"], "opus"); // compile default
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
    assert_eq!(body["normal"], "kimi");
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
    // Raw `adapter::model` strings should pass — `is_valid_model_value`
    // accepts them by construction (genai passthrough).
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
async fn post_tier_models_accepts_pinned_concrete_version() {
    // Regression: a bare concrete Anthropic version (an old model kept in the
    // catalog) must validate through the real HTTP path. Before the registry-
    // driven validator this 400'd as `unknown_model` because bare names lacked
    // a `::` and weren't a tier-alias keyword.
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

// ---------------------------------------------------------------------------
// DELETE /settings/tier-models/{tier} — revert single tier
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_tier_model_reverts_to_default() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    // Override normal → haiku, then DELETE.
    let _ = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"normal": "haiku"}),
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
        body["normal"], "kimi",
        "DELETE must revert to compile default"
    );
}

#[tokio::test]
async fn delete_tier_model_idempotent_when_not_overridden() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    // DELETE on a tier that was never POSTed should still 204 (idempotent).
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

// ---------------------------------------------------------------------------
// GET / POST /settings/models/default — default-tier selector
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// SSE event emission
// ---------------------------------------------------------------------------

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
        serde_json::json!({"normal": "haiku", "powerful": "opus"}),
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
                assert_eq!(model.as_deref(), Some("haiku"));
                seen_normal = true;
            } else if tier == "powerful" {
                assert_eq!(model.as_deref(), Some("opus"));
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
        serde_json::json!({"normal": "haiku"}),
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

// ---------------------------------------------------------------------------
// Auth gate
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Loader behavior
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_tier_settings_falls_back_for_missing_keys() {
    // DB has only `tier_cheap` set; the loader must populate the other
    // two slots from saturn.toml/compile defaults.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::TIER_KEY_CHEAP, "haiku")
        .await
        .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config).await.unwrap();
    assert_eq!(tiers.cheap_alias, "haiku");
    assert_eq!(tiers.normal_alias, "kimi"); // compile default
    assert_eq!(tiers.powerful_alias, "opus"); // compile default
    assert_eq!(tiers.default_tier, "normal"); // compile default
}

#[tokio::test]
async fn get_tier_settings_falls_back_for_unresolvable_alias() {
    // DB stores an alias that doesn't resolve against the current models
    // map (operator removed a `[models.*]` entry the alias pointed at).
    // Loader must WARN + fall back to compile default.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(
        &pool,
        saturn::db::TIER_KEY_NORMAL,
        "ghost-alias-no-longer-exists",
    )
    .await
    .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config).await.unwrap();
    assert_eq!(
        tiers.normal_alias, "kimi",
        "unresolvable stored alias must fall back to compile default"
    );
}

#[tokio::test]
async fn get_tier_settings_falls_back_for_invalid_default_tier() {
    // DB stores a default_tier that isn't cheap/normal/powerful — loader
    // must WARN + fall back to dispatcher.default_model compile default.
    let pool = crate::common::test_pool().await;
    saturn::db::set_setting(&pool, saturn::db::TIER_KEY_DEFAULT, "spicy")
        .await
        .unwrap();

    let config = saturn::config::Config::default();
    let tiers = saturn::db::get_tier_settings(&pool, &config).await.unwrap();
    assert_eq!(
        tiers.default_tier, "normal",
        "invalid stored default_tier must fall back to compile default"
    );
}

// ---------------------------------------------------------------------------
// End-to-end resolution: default-tier selector picks the right slot
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_tier_routing_selects_correct_resolved_model() {
    // POST default_tier=powerful + tier_powerful=haiku → the loader's
    // ResolvedTiers must have default_model = "claude-haiku-4-5"
    // (haiku's resolved form). This is the contract the dispatcher relies on
    // when an agent has `model = None`.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let _ = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"powerful": "haiku"}),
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
    let tiers = saturn::db::get_tier_settings(&pool, &config).await.unwrap();
    assert_eq!(tiers.default_tier, "powerful");
    assert_eq!(tiers.powerful_alias, "haiku");
    assert_eq!(tiers.powerful, "claude-haiku-4-5"); // haiku resolves to a bare genai name
    assert_eq!(
        tiers.default_model, "claude-haiku-4-5",
        "default_model must mirror the selected tier's resolved value"
    );
    // Direct resolver round-trip lock.
    assert_eq!(tiers.resolve(None).unwrap(), "claude-haiku-4-5");
}

// ---------------------------------------------------------------------------
// Compile-default tier aliases must be distinct, valid models
// ---------------------------------------------------------------------------

#[test]
fn tier_compile_defaults_resolve_to_three_distinct_models() {
    // Locks the contract that `default_tier_cheap/normal/powerful` cannot
    // silently collapse to the same model again. Each default must (a) pass
    // `is_valid_model_value` and (b) resolve via `resolve_model` to a
    // distinct genai string — otherwise the tier system is degenerate.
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
