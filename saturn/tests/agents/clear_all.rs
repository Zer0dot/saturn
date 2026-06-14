//! Behavioral coverage for `POST /agents/clear-all` (canvas-wide drain).
//!
//! Locks the contract laid out in
//! `(private notes)`:
//! - Pass 1: per agent, fail outgoing asks + awaiting-user callbacks.
//! - Pass 2: per agent, drain unprocessed inbox messages (sweeps Pass 1's
//!   cascade byproducts + pre-existing queued work via
//!   `apply_inbox_message_cascade`).
//! - Cascade-dedup guard: callbacks already failed by Pass 1 don't
//!   re-emit `CallbackFailed` / `UserCallbackFailed` SSE on the Pass 2
//!   drain.
//! - `AgentsInboxesCleared` SSE event fires once at the end with aggregate
//!   counters.
//! - Terminated agents are skipped (list filter).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use tower::ServiceExt;

fn post(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn clear_all_drains_every_non_terminated_agent_inbox() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;
    crate::common::create_test_message(&pool, &a.id, "hello a").await;
    crate::common::create_test_message(&pool, &b.id, "hello b").await;
    crate::common::create_test_message(&pool, &b.id, "more for b").await;

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["agents_cleared"], 2);
    assert_eq!(body["messages_deleted_total"], 3);

    for agent_id in [&a.id, &b.id] {
        let inbox = db::get_agent_inbox(&pool, agent_id, false).await.unwrap();
        assert!(
            inbox.is_empty(),
            "agent {} inbox must be empty after clear-all",
            agent_id
        );
    }
}

#[tokio::test]
async fn clear_all_skips_terminated_agents() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let alive = crate::common::create_test_agent(&pool, "alive", None).await;
    let dead = crate::common::create_test_agent(&pool, "ghost", None).await;
    db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    // Inject a message directly into the terminated agent's inbox — clear-all
    // must NOT touch it (terminated agents are excluded from list_agents).
    crate::common::create_test_message(&pool, &dead.id, "untouched").await;
    crate::common::create_test_message(&pool, &alive.id, "queued").await;

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["agents_cleared"], 1);
    assert_eq!(body["messages_deleted_total"], 1);

    let alive_inbox = db::get_agent_inbox(&pool, &alive.id, false).await.unwrap();
    assert!(alive_inbox.is_empty());
    let dead_inbox = db::get_agent_inbox(&pool, &dead.id, false).await.unwrap();
    assert_eq!(
        dead_inbox.len(),
        1,
        "terminated agent's inbox must NOT be drained"
    );
}

#[tokio::test]
async fn clear_all_fails_outgoing_asks_and_drains_pass1_byproducts() {
    // A asks B; B asks A. Clear-all's Pass 1 writes cascade callback_failed
    // messages into both inboxes (A's into B, B's into A). Pass 2 drains
    // those byproducts. Net: NEITHER inbox has any leftover after the loop.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;
    let cb_a_asks_b = crate::common::create_test_callback(&pool, &a.id, Some(&b.id), 30).await;
    let cb_b_asks_a = crate::common::create_test_callback(&pool, &b.id, Some(&a.id), 30).await;

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["agents_cleared"], 2);
    assert_eq!(
        body["outbound_callbacks_failed"], 2,
        "both A→B and B→A failed"
    );

    // Both callbacks Failed.
    for cb_id in [&cb_a_asks_b.id, &cb_b_asks_a.id] {
        let cb = db::get_callback(&pool, cb_id).await.unwrap().unwrap();
        assert_eq!(cb.status, CallbackStatus::Failed);
    }

    // Inboxes empty — Pass 2 drained both cascade byproducts.
    for agent_id in [&a.id, &b.id] {
        let inbox = db::get_agent_inbox(&pool, agent_id, false).await.unwrap();
        assert!(
            inbox.is_empty(),
            "agent {} inbox must be empty post-clear",
            agent_id
        );
    }
}

#[tokio::test]
async fn clear_all_fails_awaiting_user_callbacks() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    // ask_user callback shape: agent asker, user responder (to_agent = None).
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        None,
        30,
        None,
        Some("what's your name?"),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["awaiting_user_callbacks_failed"], 1);

    let row = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(row.status, CallbackStatus::Failed);
}

#[tokio::test]
async fn clear_all_dedup_guard_prevents_double_cascade() {
    // Locks the cascade-dedup guard in `apply_inbox_message_cascade`. Setup
    // mimics Pass 1's effect: a callback_request message exists in the
    // responder's inbox + the linked callback is already failed. Pass 2's
    // drain MUST NOT re-cascade (write a duplicate callback_failed message
    // into the asker's inbox).
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        30,
        None,
        Some("status?"),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    // Pre-fail the callback (simulates Pass 1 having run).
    sqlx::query("UPDATE callbacks SET status = 'failed' WHERE id = ?")
        .bind(&cb.id)
        .execute(&pool)
        .await
        .unwrap();
    // Seed a callback_request message into the responder's inbox that
    // points at the (now-failed) callback.
    db::create_message(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        &responder.id,
        MessageType::CallbackRequest,
        None,
        "status?",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Dedup-guard observable side-effect: cascade did NOT write a
    // callback_failed message into the asker's inbox for this pre-failed
    // callback. Without the guard, `apply_inbox_message_cascade` would
    // re-fire CallbackFailed and write a cascade inbox message.
    let asker_inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    assert!(
        asker_inbox.is_empty(),
        "dedup guard should prevent re-cascading for an already-failed callback; \
         got {} messages in asker's inbox",
        asker_inbox.len()
    );
}

#[tokio::test]
async fn clear_all_emits_single_agents_inboxes_cleared_event() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let _a = crate::common::create_test_agent(&pool, "a", None).await;
    let _b = crate::common::create_test_agent(&pool, "b", None).await;
    let mut rx = events_tx.subscribe();

    app.oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();

    let mut count = 0;
    let mut event_seen: Option<SystemEvent> = None;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if matches!(ev, SystemEvent::AgentsInboxesCleared { .. }) {
            count += 1;
            event_seen = Some(ev);
        }
    }
    assert_eq!(count, 1, "exactly one AgentsInboxesCleared event must fire");
    if let Some(SystemEvent::AgentsInboxesCleared { agents_cleared, .. }) = event_seen {
        assert_eq!(agents_cleared, 2);
    } else {
        panic!("expected AgentsInboxesCleared variant");
    }
}

#[tokio::test]
async fn clear_all_returns_aggregate_counters() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;
    let _cb = crate::common::create_test_callback(&pool, &a.id, Some(&b.id), 30).await;
    crate::common::create_test_message(&pool, &a.id, "queued1").await;
    crate::common::create_test_message(&pool, &b.id, "queued2").await;

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert!(body["agents_cleared"].is_number());
    assert!(body["messages_deleted_total"].is_number());
    assert!(body["outbound_callbacks_failed"].is_number());
    assert!(body["awaiting_user_callbacks_failed"].is_number());
    assert!(body["inbound_callbacks_failed"].is_number());
    assert!(body["auto_terminated_forks"].is_number());
}

#[tokio::test]
async fn clear_all_empty_canvas_returns_zeros() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let dead = crate::common::create_test_agent(&pool, "ghost", None).await;
    db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let resp = app
        .oneshot(post("/api/v1/agents/clear-all", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["agents_cleared"], 0);
    assert_eq!(body["messages_deleted_total"], 0);
}

#[tokio::test]
async fn clear_all_requires_auth() {
    let (app, _pool) = crate::common::test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/agents/clear-all")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
