//! Dispatcher concurrency cap: settings surface (GET/POST/DELETE) swaps the
//! live atomic + persists, boot loader falls back on invalid stored values.

use axum::http::{Method, StatusCode};
use saturn::api::AppState;
use saturn::config::Config;
use saturn::db::{self, DISPATCHER_CAP_KEY};
use saturn::events::SystemEvent;
use serde_json::json;
use std::sync::atomic::Ordering;

use crate::common::{drain, test_app, test_pool, Api};
use crate::support::app_as;

const CAP: &str = "/api/v1/settings/dispatcher-cap";

fn live_cap(state: &AppState) -> usize {
    state.dispatcher_cap.load(Ordering::Relaxed)
}

async fn stored_cap(state: &AppState) -> Option<String> {
    db::get_setting(&state.pool, DISPATCHER_CAP_KEY)
        .await
        .unwrap()
}

/// Values of every `SettingsDispatcherCapUpdated` queued on `rx`.
fn cap_events(rx: &mut tokio::sync::broadcast::Receiver<SystemEvent>) -> Vec<usize> {
    let mut values = Vec::new();
    for event in drain(rx) {
        if let SystemEvent::SettingsDispatcherCapUpdated { value, .. } = event {
            values.push(value);
        }
    }
    values
}

#[tokio::test]
async fn get_returns_config_default_when_unset() {
    let (api, _) = app_as(Config::default(), "test_user").await;
    let body = api.get(CAP).await.ok();
    let default = Config::default().dispatcher.max_concurrent;
    assert_eq!(body["value"], default as i64);
    assert_eq!(body["config_default"], default as i64);
}

#[tokio::test]
async fn post_updates_live_cap_persists_and_emits_sse() {
    let (api, state) = app_as(Config::default(), "test_user").await;
    let mut rx = state.events.subscribe();

    api.post(CAP, json!({ "value": 9 }))
        .await
        .is(StatusCode::NO_CONTENT);
    assert_eq!(
        live_cap(&state),
        9,
        "the dispatcher sees 9 on its next tick"
    );
    assert_eq!(stored_cap(&state).await.as_deref(), Some("9"));
    assert_eq!(api.get(CAP).await.ok()["value"], 9);
    assert_eq!(
        cap_events(&mut rx),
        [9],
        "SettingsDispatcherCapUpdated SSE must fire on POST"
    );
}

#[tokio::test]
async fn post_rejects_zero_and_non_numeric() {
    let (api, state) = app_as(Config::default(), "test_user").await;
    let default = state.config.dispatcher.max_concurrent;

    api.post(CAP, json!({ "value": 0 }))
        .await
        .code(StatusCode::BAD_REQUEST, "invalid_cap");
    let status = api.post(CAP, json!({ "value": "lots" })).await.status;
    assert!(status.is_client_error(), "non-numeric: {status}");

    assert_eq!(
        live_cap(&state),
        default,
        "rejected writes keep the live cap"
    );
    assert_eq!(
        stored_cap(&state).await,
        None,
        "rejected writes store nothing"
    );
}

#[tokio::test]
async fn delete_reverts_to_config_default_and_emits_sse() {
    let (api, state) = app_as(Config::default(), "test_user").await;
    let default = state.config.dispatcher.max_concurrent;
    api.post(CAP, json!({ "value": 3 })).await;
    assert_eq!(live_cap(&state), 3);

    let mut rx = state.events.subscribe();
    api.delete(CAP).await.is(StatusCode::NO_CONTENT);
    assert_eq!(live_cap(&state), default);
    assert_eq!(stored_cap(&state).await, None);
    assert_eq!(
        cap_events(&mut rx),
        [default],
        "SettingsDispatcherCapUpdated SSE must fire on DELETE"
    );
}

/// GET's `config_default` and the DELETE revert are config-sourced, not a
/// hardcoded compile default.
#[tokio::test]
async fn custom_config_default_flows_through_get_and_delete() {
    let mut config = Config::default();
    config.dispatcher.max_concurrent = 11;
    let (api, state) = app_as(config, "test_user").await;

    let body = api.get(CAP).await.ok();
    assert_eq!(body["value"], 11);
    assert_eq!(body["config_default"], 11);

    api.post(CAP, json!({ "value": 3 })).await;
    let body = api.get(CAP).await.ok();
    assert_eq!(body["value"], 3);
    assert_eq!(
        body["config_default"], 11,
        "POST must not shift the default"
    );

    api.delete(CAP).await;
    assert_eq!(live_cap(&state), 11);
}

/// The loop feeds the atomic to `available_dispatch_slots` every tick, so a
/// settings POST resizes the very next batch.
#[tokio::test]
async fn dispatch_slot_math_consumes_the_swapped_cap() {
    use saturn::dispatcher::available_dispatch_slots;

    let (api, state) = app_as(Config::default(), "test_user").await;
    for (cap, expected_with_one_executing) in [(2, 1), (5, 4), (1, 0)] {
        api.post(CAP, json!({ "value": cap })).await;
        assert_eq!(
            available_dispatch_slots(live_cap(&state), 1, 0),
            expected_with_one_executing,
            "cap {cap} with 1 executing"
        );
    }
}

/// Boot: a stored setting wins over config; garbage or a zero stored value
/// falls back instead of bricking dispatch.
#[tokio::test]
async fn boot_loader_prefers_stored_and_falls_back_on_invalid() {
    let pool = test_pool().await;
    let config = Config::default();
    let default = config.dispatcher.max_concurrent;

    for (stored, expected) in [
        (None, default),
        (Some("7"), 7),
        (Some("0"), default),
        (Some("-2"), default),
        (Some("many"), default),
        (Some(""), default),
    ] {
        if let Some(stored) = stored {
            db::set_setting(&pool, DISPATCHER_CAP_KEY, stored)
                .await
                .unwrap();
        }
        let cap = db::get_dispatcher_cap(&pool, &config).await.unwrap();
        assert_eq!(cap, expected, "stored {stored:?} must load as {expected}");
    }
}

#[tokio::test]
async fn dispatcher_cap_endpoints_require_auth() {
    let (app, _) = test_app().await;
    let anon = Api::anon(&app);
    for method in [Method::GET, Method::POST, Method::DELETE] {
        let status = anon.call(method.clone(), CAP, None).await.status;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} /settings/dispatcher-cap must require auth"
        );
    }
}
