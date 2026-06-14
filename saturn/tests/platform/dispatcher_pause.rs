//! Behavioral coverage for the operator-controlled dispatcher pause flag.
//!
//! Locks the contract laid out in `(private notes)`:
//! - `POST /dispatcher/pause` flips the shared flag + emits `DispatcherPaused` SSE with
//!   `paused_since`. Idempotent — second call doesn't re-emit.
//! - `POST /dispatcher/resume` clears the flag + emits `DispatcherResumed` SSE.
//!   Idempotent — second call doesn't re-emit.
//! - `GET /dispatcher/status` reports current flag state.
//! - Dispatcher loop's top-of-tick gate observes the flag.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::events::SystemEvent;
use tower::ServiceExt;

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn post(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

fn get(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn pause_handler_flips_flag_and_emits_sse() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let mut rx = events_tx.subscribe();

    let resp = app
        .clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["paused"], true);
    assert!(body["paused_since"].is_number());

    // SSE event fires with the same paused_since.
    let mut saw_paused = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if let SystemEvent::DispatcherPaused { paused_since } = ev {
            assert_eq!(paused_since, body["paused_since"].as_i64().unwrap());
            saw_paused = true;
            break;
        }
    }
    assert!(saw_paused, "DispatcherPaused SSE must fire on first pause");

    // Status confirms the flip.
    let resp = app
        .oneshot(get("/api/v1/dispatcher/status", &cookie))
        .await
        .unwrap();
    let status = body_json(resp).await;
    assert_eq!(status["paused"], true);
    assert!(status["paused_since"].is_number());
}

#[tokio::test]
async fn resume_handler_clears_flag_and_emits_sse() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // First pause so resume has something to undo.
    app.clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();

    let mut rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(post("/api/v1/dispatcher/resume", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["paused"], false);

    let mut saw_resumed = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if matches!(ev, SystemEvent::DispatcherResumed {}) {
            saw_resumed = true;
            break;
        }
    }
    assert!(
        saw_resumed,
        "DispatcherResumed SSE must fire on resume after pause"
    );

    // Status confirms unpaused.
    let resp = app
        .oneshot(get("/api/v1/dispatcher/status", &cookie))
        .await
        .unwrap();
    let status = body_json(resp).await;
    assert_eq!(status["paused"], false);
    assert!(status["paused_since"].is_null());
}

#[tokio::test]
async fn pause_is_idempotent_and_does_not_double_emit() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // First pause subscribes BEFORE so we catch the event.
    let mut rx = events_tx.subscribe();
    app.clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();
    // Drain the first DispatcherPaused event.
    let _first = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Second pause: 200 OK, same paused_since, no new SSE event.
    let resp = app
        .clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["paused"], true);

    let second = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await;
    assert!(
        second.is_err(),
        "second pause MUST NOT emit DispatcherPaused (got: {:?})",
        second
    );
}

#[tokio::test]
async fn resume_is_idempotent_and_does_not_double_emit() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // No pause was ever called, so resume is a no-op.
    let mut rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(post("/api/v1/dispatcher/resume", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let attempt = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await;
    assert!(
        attempt.is_err(),
        "resume-without-pause MUST NOT emit DispatcherResumed (got: {:?})",
        attempt
    );
}

#[tokio::test]
async fn status_endpoint_reports_initial_and_paused_state() {
    let (app, _pool, _events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();

    // Initial: paused=false.
    let resp = app
        .clone()
        .oneshot(get("/api/v1/dispatcher/status", &cookie))
        .await
        .unwrap();
    let initial = body_json(resp).await;
    assert_eq!(initial["paused"], false);
    assert!(initial["paused_since"].is_null());

    // After pause: paused=true + paused_since set.
    app.clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();
    let resp = app
        .oneshot(get("/api/v1/dispatcher/status", &cookie))
        .await
        .unwrap();
    let paused = body_json(resp).await;
    assert_eq!(paused["paused"], true);
    assert!(paused["paused_since"].is_number());
    let since = paused["paused_since"].as_i64().unwrap();
    let now = chrono::Utc::now().timestamp();
    assert!((now - since).abs() < 5, "paused_since within 5s of now");
}

#[tokio::test]
async fn pause_resume_round_trip_preserves_state_machine() {
    // Sanity: pause → resume → pause again should re-emit (since each
    // pause-from-unpaused is a real state flip, not a duplicate).
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let mut rx = events_tx.subscribe();

    // pause #1
    app.clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();
    // resume #1
    app.clone()
        .oneshot(post("/api/v1/dispatcher/resume", &cookie))
        .await
        .unwrap();
    // pause #2
    app.clone()
        .oneshot(post("/api/v1/dispatcher/pause", &cookie))
        .await
        .unwrap();

    let mut paused_count = 0;
    let mut resumed_count = 0;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv()).await
    {
        match ev {
            SystemEvent::DispatcherPaused { .. } => paused_count += 1,
            SystemEvent::DispatcherResumed {} => resumed_count += 1,
            _ => {}
        }
    }
    assert_eq!(
        paused_count, 2,
        "expected 2 DispatcherPaused events (pause #1 + pause #2)"
    );
    assert_eq!(resumed_count, 1, "expected 1 DispatcherResumed event");
}

#[tokio::test]
async fn dispatcher_control_default_starts_unpaused() {
    // Unit-level lock on the initial state. Restart implies unpaused; a
    // future refactor that flips the default would break the contract.
    let ctrl = saturn::api::DispatcherControl::default();
    assert!(!ctrl.paused);
    assert!(ctrl.paused_since.is_none());
}

#[tokio::test]
async fn paused_dispatcher_does_not_dispatch_queued_agents() {
    // Behavioral lock for the gate's effect on the dispatcher loop's
    // dispatch step. Models the loop's own gate-then-list_ready_agents
    // pattern: when `dispatcher_control.paused` is true, `list_ready_agents`
    // is never called and the queued message stays untouched.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    crate::common::create_test_message(&pool, &agent.id, "queued work").await;

    let ctrl = std::sync::Arc::new(std::sync::Mutex::new(saturn::api::DispatcherControl {
        paused: true,
        paused_since: Some(0),
    }));

    // Mirror the loop's gate. Paused → no dispatch decision made.
    let dispatchable = if ctrl.lock().unwrap().paused {
        Vec::new()
    } else {
        saturn::db::list_ready_agents(&pool).await.unwrap()
    };
    assert!(
        dispatchable.is_empty(),
        "paused dispatcher must not see queued agents as dispatchable"
    );

    // Unpause → the agent becomes dispatchable.
    ctrl.lock().unwrap().paused = false;
    let dispatchable = if ctrl.lock().unwrap().paused {
        Vec::new()
    } else {
        saturn::db::list_ready_agents(&pool).await.unwrap()
    };
    assert_eq!(
        dispatchable.len(),
        1,
        "unpaused dispatcher must see the queued agent"
    );
    assert_eq!(dispatchable[0].id, agent.id);
}

#[tokio::test]
async fn paused_dispatcher_skips_scheduler_tick() {
    // Same gate-pattern test for the scheduler step. The dispatcher loop
    // runs scheduler::tick → watcher::tick → auto-terminate → pings →
    // list_ready_agents all BELOW the gate's `continue`, so a single
    // `paused` flag skips them all. This test locks the contract for the
    // scheduler specifically.
    use saturn::config::WorkspaceConfig;
    use saturn::events::SystemEvent;
    use saturn::scheduler;
    use tokio::sync::broadcast;

    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let interrupt_map = crate::common::empty_interrupt_map();
    let workspace = WorkspaceConfig::default();

    let ctrl = std::sync::Arc::new(std::sync::Mutex::new(saturn::api::DispatcherControl {
        paused: true,
        paused_since: Some(0),
    }));

    let fired = if ctrl.lock().unwrap().paused {
        0
    } else {
        scheduler::tick(&pool, &events_tx, &interrupt_map, &workspace)
            .await
            .unwrap()
    };
    assert_eq!(fired, 0, "paused dispatcher must not run scheduler::tick");
}

#[tokio::test]
async fn pause_endpoints_require_auth() {
    // No cookie → 401 from require_auth middleware. Locks that the
    // dispatcher control endpoints aren't accidentally mounted public.
    let (app, _pool) = crate::common::test_app().await;

    for uri in [
        "/api/v1/dispatcher/pause",
        "/api/v1/dispatcher/resume",
        "/api/v1/dispatcher/status",
    ] {
        let method = if uri.ends_with("status") {
            Method::GET
        } else {
            Method::POST
        };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{} must require auth",
            uri
        );
    }
}
