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
            ..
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

const SETTINGS_EFFORT: &str = "/api/v1/settings/reasoning-effort";

async fn tier_models(app: &axum::Router, cookie: &str) -> serde_json::Value {
    crate::common::body_json(get_uri(app.clone(), SETTINGS_TIER_MODELS, cookie).await).await
}

#[tokio::test]
async fn models_expose_reasoning_efforts_in_canonical_order() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body = crate::common::body_json(get_uri(app, "/api/v1/models", &cookie).await).await;
    let efforts = |id: &str| {
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} listed"))["reasoning_efforts"]
            .clone()
    };
    assert_eq!(
        efforts("claude-opus-4-8"),
        serde_json::json!(["off", "low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(
        efforts("claude-haiku-4-5"),
        serde_json::json!(["off", "low", "medium", "high"])
    );
    assert_eq!(
        efforts("kimi-k3"),
        serde_json::json!(["low", "medium", "high"])
    );
}

#[tokio::test]
async fn get_tier_models_returns_default_tier_and_efforts() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body = tier_models(&app, &cookie).await;
    assert_eq!(body["default_tier"], "normal");
    // Unmigrated DB: every tier inherits the legacy global default (medium).
    assert_eq!(
        body["efforts"],
        serde_json::json!({"cheap": "medium", "normal": "medium", "powerful": "medium"})
    );
}

#[tokio::test]
async fn post_tier_models_sparse_effort_only_update() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"efforts": {"powerful": "max"}}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body = tier_models(&app, &cookie).await;
    assert_eq!(body["efforts"]["powerful"], "max");
    assert_eq!(body["efforts"]["cheap"], "medium");
    assert_eq!(body["powerful"], "claude-opus-4-8");
}

#[tokio::test]
async fn post_tier_models_applies_models_efforts_and_default_together() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({
            "cheap": "claude-opus-4-8",
            "default_tier": "cheap",
            "efforts": {"cheap": "xhigh", "normal": "low"}
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body = tier_models(&app, &cookie).await;
    assert_eq!(body["cheap"], "claude-opus-4-8");
    assert_eq!(body["default_tier"], "cheap");
    assert_eq!(body["efforts"]["cheap"], "xhigh");
    assert_eq!(body["efforts"]["normal"], "low");
}

#[tokio::test]
async fn post_tier_models_validation_failure_persists_nothing() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    // Valid model + default, but haiku can't take xhigh: whole request fails.
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({
            "normal": "claude-opus-4-8",
            "default_tier": "powerful",
            "efforts": {"normal": "max", "cheap": "xhigh"}
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = crate::common::body_json(resp).await;
    assert_eq!(err["code"], "unsupported_effort", "{err}");
    for key in [
        saturn::db::TIER_KEY_NORMAL,
        saturn::db::TIER_KEY_DEFAULT,
        saturn::db::TIER_EFFORT_KEY_NORMAL,
        saturn::db::TIER_EFFORT_KEY_CHEAP,
    ] {
        assert_eq!(saturn::db::get_setting(&pool, key).await.unwrap(), None);
    }
    let body = tier_models(&app, &cookie).await;
    assert_eq!(body["normal"], "kimi-k2.6");
    assert_eq!(body["default_tier"], "normal");
}

#[tokio::test]
async fn post_tier_models_rejects_unsupported_and_invalid_efforts() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    for (body, code) in [
        // kimi-k2.6 (normal) has no xhigh: no silent clamp.
        (
            serde_json::json!({"efforts": {"normal": "xhigh"}}),
            "unsupported_effort",
        ),
        // Validated against the *resulting* model.
        (
            serde_json::json!({"powerful": "claude-haiku-4-5", "efforts": {"powerful": "max"}}),
            "unsupported_effort",
        ),
        // null is only valid for a non-adjustable model.
        (
            serde_json::json!({"efforts": {"cheap": null}}),
            "unsupported_effort",
        ),
        (
            serde_json::json!({"efforts": {"cheap": "ultra"}}),
            "invalid_reasoning_effort",
        ),
        (serde_json::json!({"default_tier": "spicy"}), "invalid_tier"),
        (serde_json::json!({"efforts": {}}), "empty_body"),
    ] {
        let resp = post_json(app.clone(), SETTINGS_TIER_MODELS, &cookie, body.clone()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
        let err = crate::common::body_json(resp).await;
        assert_eq!(err["code"], code, "{body}: {err}");
    }
}

#[tokio::test]
async fn post_tier_models_model_change_applies_middle_rule() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let set = |body: serde_json::Value| post_json(app.clone(), SETTINGS_TIER_MODELS, &cookie, body);
    assert_eq!(
        set(serde_json::json!({"efforts": {"powerful": "max"}}))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    // haiku has no max → middle level (medium).
    assert_eq!(
        set(serde_json::json!({"powerful": "claude-haiku-4-5"}))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        tier_models(&app, &cookie).await["efforts"]["powerful"],
        "medium"
    );

    // A supported stored effort survives the model change.
    set(serde_json::json!({"efforts": {"cheap": "high"}})).await;
    set(serde_json::json!({"cheap": "claude-opus-4-8"})).await;
    assert_eq!(tier_models(&app, &cookie).await["efforts"]["cheap"], "high");
}

#[tokio::test]
async fn post_tier_models_emits_effort_and_default_events() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-effort-tester")
        .await
        .unwrap();
    let resp = post_json(
        app,
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"default_tier": "powerful", "efforts": {"powerful": "max"}}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let mut tiers = Vec::new();
    let mut default = None;
    while let Ok(event) = rx.try_recv() {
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
async fn legacy_reasoning_effort_aliases_default_tier_effort() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = post_json(
        app.clone(),
        SETTINGS_EFFORT,
        &cookie,
        serde_json::json!({"value": "high"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let body = tier_models(&app, &cookie).await;
    assert_eq!(body["efforts"]["normal"], "high");
    assert_eq!(body["efforts"]["cheap"], "medium");
    let got = crate::common::body_json(get_uri(app.clone(), SETTINGS_EFFORT, &cookie).await).await;
    assert_eq!(got["value"], "high");

    // Validated against the default tier's model (kimi-k2.6: no max).
    let resp = post_json(
        app.clone(),
        SETTINGS_EFFORT,
        &cookie,
        serde_json::json!({"value": "max"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::common::body_json(resp).await["code"],
        "unsupported_effort"
    );

    // Follows the default tier.
    post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"default_tier": "powerful", "efforts": {"powerful": "xhigh"}}),
    )
    .await;
    let got = crate::common::body_json(get_uri(app, SETTINGS_EFFORT, &cookie).await).await;
    assert_eq!(got["value"], "xhigh");
}

#[tokio::test]
async fn seed_tier_efforts_migrates_legacy_default_idempotently() {
    let pool = crate::common::test_pool().await;
    let config = saturn::config::Config::default();
    saturn::db::set_setting(&pool, saturn::db::REASONING_EFFORT_KEY, "max")
        .await
        .unwrap();
    let discovered = Vec::new();
    let custom = Default::default();
    let seed = || saturn::db::seed_tier_efforts(&pool, &config, &discovered, &custom);
    seed().await.unwrap();
    let get = |key| saturn::db::get_setting(&pool, key);
    // opus supports max; haiku/kimi-k2.6 don't → middle rule.
    assert_eq!(
        get(saturn::db::TIER_EFFORT_KEY_POWERFUL)
            .await
            .unwrap()
            .as_deref(),
        Some("max")
    );
    assert_eq!(
        get(saturn::db::TIER_EFFORT_KEY_CHEAP)
            .await
            .unwrap()
            .as_deref(),
        Some("medium")
    );
    assert_eq!(
        get(saturn::db::TIER_EFFORT_KEY_NORMAL)
            .await
            .unwrap()
            .as_deref(),
        Some("medium")
    );

    // Rerun after the legacy value changes leaves seeded keys alone.
    saturn::db::set_setting(&pool, saturn::db::REASONING_EFFORT_KEY, "low")
        .await
        .unwrap();
    seed().await.unwrap();
    assert_eq!(
        get(saturn::db::TIER_EFFORT_KEY_POWERFUL)
            .await
            .unwrap()
            .as_deref(),
        Some("max")
    );
    let tiers = saturn::db::get_tier_settings(&pool, &config, &Vec::new(), &Default::default())
        .await
        .unwrap();
    assert_eq!(tiers.efforts.powerful.as_deref(), Some("max"));
    assert_eq!(tiers.reasoning_effort, "medium"); // default tier = normal
}

fn legacy_effort_events(rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::SettingsReasoningEffortUpdated { value, .. } = event {
            out.push(value);
        }
    }
    out
}

/// #463 legacy UI: any route that moves the default-tier effort alias must
/// emit `settings.reasoning_effort_updated` so open legacy sessions refresh.
#[tokio::test]
async fn default_tier_effort_changes_emit_legacy_reasoning_effort_event() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "sse-legacy-effort")
        .await
        .unwrap();
    let legacy = |app| async {
        crate::common::body_json(get_uri(app, SETTINGS_EFFORT, &cookie).await).await["value"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let start = legacy(app.clone()).await;

    // Non-default tier effort: alias unchanged, no legacy event.
    let other = if start == "low" { "high" } else { "low" };
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"efforts": {"cheap": other}}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(legacy_effort_events(&mut rx).is_empty());

    // Default moved via /models/default to a tier with a different effort.
    let resp = post_json(
        app.clone(),
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "cheap"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(legacy_effort_events(&mut rx), vec![other.to_string()]);
    assert_eq!(legacy(app.clone()).await, other);

    // Default-tier effort changed via /tier-models.
    let resp = post_json(
        app.clone(),
        SETTINGS_TIER_MODELS,
        &cookie,
        serde_json::json!({"efforts": {"cheap": start.clone()}}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(legacy_effort_events(&mut rx), vec![start.clone()]);

    // Re-selecting the same default: no change, no event.
    let resp = post_json(
        app.clone(),
        SETTINGS_DEFAULT,
        &cookie,
        serde_json::json!({"tier": "cheap"}),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(legacy_effort_events(&mut rx).is_empty());
}
