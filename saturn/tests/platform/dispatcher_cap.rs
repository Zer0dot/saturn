//! Dispatcher concurrency cap: settings surface (GET/POST/DELETE) swaps the
//! live atomic + persists, boot loader falls back on invalid stored values.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::events::SystemEvent;
use std::sync::atomic::Ordering;
use tower::ServiceExt;

use crate::common::{body_json, get_req};

fn json_req(method: Method, uri: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Cookie", cookie)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn bare_req(method: Method, uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn get_returns_config_default_when_unset() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    let resp = app
        .oneshot(get_req("/api/v1/settings/dispatcher-cap", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let default = saturn::config::Config::default().dispatcher.max_concurrent;
    assert_eq!(body["value"], default as i64);
    assert_eq!(body["config_default"], default as i64);
}

#[tokio::test]
async fn post_updates_live_cap_persists_and_emits_sse() {
    let config = saturn::config::Config::default();
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let mut rx = state.events.subscribe();

    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
            serde_json::json!({ "value": 9 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Live atomic swapped — the dispatcher sees 9 on its next tick.
    assert_eq!(state.dispatcher_cap.load(Ordering::Relaxed), 9);

    // Persisted, so a restart reloads it.
    let stored = saturn::db::get_setting(&state.pool, saturn::db::DISPATCHER_CAP_KEY)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("9"));

    let resp = app
        .oneshot(get_req("/api/v1/settings/dispatcher-cap", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["value"], 9);

    let mut saw = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if let SystemEvent::SettingsDispatcherCapUpdated { value, .. } = ev {
            assert_eq!(value, 9);
            saw = true;
            break;
        }
    }
    assert!(saw, "SettingsDispatcherCapUpdated SSE must fire on POST");
}

#[tokio::test]
async fn post_rejects_zero_and_non_numeric() {
    let config = saturn::config::Config::default();
    let default = config.dispatcher.max_concurrent;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
            serde_json::json!({ "value": 0 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_cap");

    let resp = app
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
            serde_json::json!({ "value": "lots" }),
        ))
        .await
        .unwrap();
    assert!(resp.status().is_client_error());

    // Rejected writes must not touch the live cap or the settings row.
    assert_eq!(state.dispatcher_cap.load(Ordering::Relaxed), default);
    let stored = saturn::db::get_setting(&state.pool, saturn::db::DISPATCHER_CAP_KEY)
        .await
        .unwrap();
    assert_eq!(stored, None);
}

#[tokio::test]
async fn delete_reverts_to_config_default_and_emits_sse() {
    let config = saturn::config::Config::default();
    let default = config.dispatcher.max_concurrent;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    app.clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
            serde_json::json!({ "value": 3 }),
        ))
        .await
        .unwrap();
    assert_eq!(state.dispatcher_cap.load(Ordering::Relaxed), 3);

    let mut rx = state.events.subscribe();
    let resp = app
        .clone()
        .oneshot(bare_req(
            Method::DELETE,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(state.dispatcher_cap.load(Ordering::Relaxed), default);
    let stored = saturn::db::get_setting(&state.pool, saturn::db::DISPATCHER_CAP_KEY)
        .await
        .unwrap();
    assert_eq!(stored, None);

    let mut saw = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if let SystemEvent::SettingsDispatcherCapUpdated { value, .. } = ev {
            assert_eq!(value, default);
            saw = true;
            break;
        }
    }
    assert!(saw, "SettingsDispatcherCapUpdated SSE must fire on DELETE");
}

#[tokio::test]
async fn custom_config_default_flows_through_get_and_delete() {
    // Non-default config value: pins that GET's `config_default` and the
    // DELETE revert are config-sourced, not a hardcoded compile default.
    let mut config = saturn::config::Config::default();
    config.dispatcher.max_concurrent = 11;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/settings/dispatcher-cap", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["value"], 11);
    assert_eq!(body["config_default"], 11);

    app.clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
            serde_json::json!({ "value": 3 }),
        ))
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/settings/dispatcher-cap", &cookie))
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["value"], 3);
    assert_eq!(
        body["config_default"], 11,
        "POST must not shift the default"
    );

    app.clone()
        .oneshot(bare_req(
            Method::DELETE,
            "/api/v1/settings/dispatcher-cap",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(state.dispatcher_cap.load(Ordering::Relaxed), 11);
}

#[tokio::test]
async fn dispatch_slot_math_consumes_the_swapped_cap() {
    // Mirrors the loop's slot gate: `available_dispatch_slots` is fed the
    // atomic every tick, so a settings POST resizes the very next batch.
    use saturn::dispatcher::available_dispatch_slots;

    let config = saturn::config::Config::default();
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    for (cap, expected_with_one_executing) in [(2, 1), (5, 4), (1, 0)] {
        app.clone()
            .oneshot(json_req(
                Method::POST,
                "/api/v1/settings/dispatcher-cap",
                &cookie,
                serde_json::json!({ "value": cap }),
            ))
            .await
            .unwrap();
        assert_eq!(
            available_dispatch_slots(state.dispatcher_cap.load(Ordering::Relaxed), 1, 0),
            expected_with_one_executing,
            "cap {cap} with 1 executing"
        );
    }
}

#[tokio::test]
async fn boot_loader_prefers_stored_and_falls_back_on_invalid() {
    // Mirrors main.rs boot: stored setting wins over config; garbage or a
    // zero stored value falls back instead of bricking dispatch.
    let pool = crate::common::test_pool().await;
    let config = saturn::config::Config::default();
    let default = config.dispatcher.max_concurrent;

    assert_eq!(
        saturn::db::get_dispatcher_cap(&pool, &config)
            .await
            .unwrap(),
        default
    );

    saturn::db::set_setting(&pool, saturn::db::DISPATCHER_CAP_KEY, "7")
        .await
        .unwrap();
    assert_eq!(
        saturn::db::get_dispatcher_cap(&pool, &config)
            .await
            .unwrap(),
        7
    );

    for bad in ["0", "-2", "many", ""] {
        saturn::db::set_setting(&pool, saturn::db::DISPATCHER_CAP_KEY, bad)
            .await
            .unwrap();
        assert_eq!(
            saturn::db::get_dispatcher_cap(&pool, &config)
                .await
                .unwrap(),
            default,
            "stored '{bad}' must fall back to the config value"
        );
    }
}

#[tokio::test]
async fn dispatcher_cap_endpoints_require_auth() {
    let (app, _pool) = crate::common::test_app().await;

    for method in [Method::GET, Method::POST, Method::DELETE] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri("/api/v1/settings/dispatcher-cap")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} /settings/dispatcher-cap must require auth"
        );
    }
}
