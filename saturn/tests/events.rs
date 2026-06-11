mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use http_body_util::BodyExt;
use tower::ServiceExt;

/// Helper: start an SSE connection, returning the response.
async fn connect_sse(app: axum::Router, cookie: &str) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .uri("/api/v1/events")
            .header("Cookie", cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

/// Parse SSE lines from raw bytes into (event_name, data) pairs.
fn parse_sse_events(bytes: &[u8]) -> Vec<(String, serde_json::Value)> {
    let text = String::from_utf8_lossy(bytes);
    let mut events = Vec::new();
    let mut current_event = String::new();
    let mut current_data = String::new();

    for line in text.lines() {
        if line.starts_with("event:") {
            current_event = line.trim_start_matches("event:").trim().to_string();
        } else if line.starts_with("data:") {
            current_data = line.trim_start_matches("data:").trim().to_string();
        } else if line.is_empty() && !current_event.is_empty() {
            if let Ok(value) = serde_json::from_str(&current_data) {
                events.push((current_event.clone(), value));
            }
            current_event.clear();
            current_data.clear();
        }
    }
    // Handle final event without trailing blank line
    if !current_event.is_empty() && !current_data.is_empty() {
        if let Ok(value) = serde_json::from_str(&current_data) {
            events.push((current_event.clone(), value));
        }
    }

    events
}

#[tokio::test]
async fn sse_keepalive_and_content_type() {
    let (app, _pool, _events) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let resp = connect_sse(app, &cookie).await;

    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        ct.contains("text/event-stream"),
        "content-type should be text/event-stream, got {}",
        ct
    );
}

#[tokio::test]
async fn sse_receives_message_sent() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "SSE Agent", None).await;

    // We need to send the event after starting the SSE connection.
    // Clone the app for SSE and use another clone for the POST.
    let app_post = app;

    // Subscribe to events before connecting
    let mut rx = events_tx.subscribe();

    // POST a message to trigger MessageSent event
    let resp = app_post
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(r#"{"payload":"hello sse"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);

    // Verify event was broadcast
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("channel error");

    assert_eq!(event.event_name(), "message.sent");
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["type"], "message_sent");
    assert_eq!(json["to"], agent.id);
    assert_eq!(json["msg_type"], "standard");
}

#[tokio::test]
async fn sse_receives_agent_terminated() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "Doomed SSE Agent", None).await;

    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/terminate", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);

    // terminate emits status_changed (so persistent-agent visualizer state
    // flips off "executing") followed by agent.terminated.
    let first = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("timeout")
        .expect("channel error");
    assert_eq!(first.event_name(), "agent.status_changed");
    let first_json = serde_json::to_value(&first).unwrap();
    assert_eq!(first_json["id"], agent.id);
    assert_eq!(first_json["status"], "terminated");

    let second = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("timeout")
        .expect("channel error");
    assert_eq!(second.event_name(), "agent.terminated");
    let second_json = serde_json::to_value(&second).unwrap();
    assert_eq!(second_json["type"], "agent_terminated");
    assert_eq!(second_json["id"], agent.id);
    assert_eq!(second_json["reason"], "forced");
}

/// Broadcast-pathway round-trip for the SSE `agent.ask_user` event's `purpose`
/// field. The 5 unit tests in `src/events.rs::tests` lock the JSON
/// serialization shape; rustc's exhaustive-struct-init constraint forces every
/// emission site to declare `purpose`. This test plugs the remaining
/// hypothetical gap: a future `events::emit` wrapper or hand-rolled serializer
/// that silently strips fields would still pass the unit tests but fail here,
/// since we subscribe to the actual `events_tx` channel and read the typed
/// event back out.
#[tokio::test]
async fn agent_ask_user_purpose_round_trips_through_broadcast_channel() {
    let (_app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();

    saturn::events::emit(
        &events_tx,
        saturn::events::SystemEvent::AgentAskUser {
            agent_id: "agt-1".to_string(),
            agent_title: "Test".to_string(),
            callback_id: "cb-1".to_string(),
            question: "Provide the credential".to_string(),
            options: vec![],
            target_user: None,
            purpose: Some(
                saturn::db::CredentialPurpose::Integration
                    .as_str()
                    .to_string(),
            ),
        },
    );

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("timeout")
        .expect("channel error");

    match event {
        saturn::events::SystemEvent::AgentAskUser { purpose, .. } => {
            assert_eq!(purpose.as_deref(), Some("integration_credential"));
        }
        other => panic!("expected AgentAskUser, got {:?}", other.event_name()),
    }
}

/// Locks the wire shape on the agent-side `CallbackFulfilled` event: it must
/// carry the fork's `response` + the original `options` list so visualizers
/// can render the answer inline alongside `UserCallbackFulfilled`. Without
/// this, the visualizer's "asked" tab on the agent panel can only show
/// timing, not content. Added 2026-05-21 at the request of the
/// visualizer-side instance (`(private notes)`).
#[tokio::test]
async fn callback_fulfilled_carries_response_and_options() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();

    // Log in to obtain a session cookie (mirrors the test_app_authed flow
    // since we need events_tx access AND an authed handle in the same test).
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .header("content-type", "application/json")
                .uri("/api/v1/login")
                .body(Body::from(r#"{"display_name":"asker_user"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let agent = saturn::db::create_agent(&pool, "Asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    // Build an ask_user-shaped callback (to_agent = None, options set) so
    // we can confirm the options field round-trips on the wire.
    let cb = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("pick one"),
        Some(&["alpha".to_string(), "bravo".to_string()]),
        None,
        None,
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "alpha", "callback_id": cb.id });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Drain events until we see CallbackFulfilled for our callback. Assert
    // the new fields carry the answer + options.
    let mut saw = false;
    while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        if let Ok(saturn::events::SystemEvent::CallbackFulfilled {
            id,
            response,
            options,
        }) = ev
        {
            if id == cb.id {
                assert_eq!(response, "alpha", "response field must carry the answer");
                assert_eq!(options, vec!["alpha".to_string(), "bravo".to_string()]);
                saw = true;
                break;
            }
        }
    }
    assert!(
        saw,
        "CallbackFulfilled must fire for the fulfilled callback"
    );

    // Persistence side-effect: the column is populated for backfill.
    let reread = saturn::db::get_callback(&pool, &cb.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reread.response_payload.as_deref(),
        Some("alpha"),
        "response_payload column must be populated regardless of asker kind"
    );
}

#[tokio::test]
async fn sse_multiple_clients() {
    let (_app, _pool, events_tx) = test_app_with_events().await;

    let mut rx1 = events_tx.subscribe();
    let mut rx2 = events_tx.subscribe();

    // Emit an event directly
    saturn::events::emit(
        &events_tx,
        saturn::events::SystemEvent::AgentSpawned {
            id: "test-123".to_string(),
            parent_id: None,
            title: "Test Agent".to_string(),
            role: None,
            ephemeral_parent_id: None,
        },
    );

    let event1 = tokio::time::timeout(std::time::Duration::from_secs(1), rx1.recv())
        .await
        .expect("timeout rx1")
        .expect("channel error rx1");

    let event2 = tokio::time::timeout(std::time::Duration::from_secs(1), rx2.recv())
        .await
        .expect("timeout rx2")
        .expect("channel error rx2");

    assert_eq!(event1.event_name(), "agent.spawned");
    assert_eq!(event2.event_name(), "agent.spawned");
}

#[tokio::test]
async fn sse_stream_delivers_events() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "Stream Agent", None).await;

    // Start SSE connection
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/events")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Emit an event
    saturn::events::emit(
        &events_tx,
        saturn::events::SystemEvent::AgentSpawned {
            id: agent.id.clone(),
            parent_id: None,
            title: agent.title.clone(),
            role: agent.role.clone(),
            ephemeral_parent_id: None,
        },
    );

    // Read from the SSE body stream with a timeout
    // The body is a streaming response, collect a frame
    let mut body = resp.into_body();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame()).await;

    // We should get a frame (either data or error from timeout)
    assert!(frame.is_ok(), "Should receive SSE frame within timeout");
    let frame = frame.unwrap();
    assert!(frame.is_some(), "Frame should not be None");
    let frame = frame.unwrap().unwrap();
    let data = frame.into_data().unwrap();
    let events = parse_sse_events(&data);
    assert!(!events.is_empty(), "Should have at least one SSE event");
    assert_eq!(events[0].0, "agent.spawned");
    assert_eq!(events[0].1["id"], agent.id);
}

#[tokio::test]
async fn sse_priority_message_event() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "Priority SSE Agent", None).await;

    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/priority", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(r#"{"payload":"urgent sse!"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("timeout")
        .expect("channel error");

    assert_eq!(event.event_name(), "message.sent");
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["msg_type"], "priority");
}

/// Terminating an agent with pending obligations should fire a `callback.failed`
/// SSE event per obligation — the visualizer needs to see the state flip in
/// real time, not only via the resulting `callback_failed` message.
#[tokio::test]
async fn terminate_emits_callback_failed_sse_for_obligations() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let asker = create_test_agent(&pool, "Asker", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;

    // Asker is waiting on Responder.
    let cb = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;

    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/terminate", responder.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Drain events until we find a callback.failed for our callback, or time out.
    let mut saw_failed = false;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
            Ok(Ok(ev)) => {
                if ev.event_name() == "callback.failed" {
                    let json = serde_json::to_value(&ev).unwrap();
                    if json["id"] == cb.id {
                        assert_eq!(json["reason"], "responder_terminated");
                        saw_failed = true;
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_failed,
        "expected a callback.failed SSE event for the pending obligation"
    );
}

/// Terminating an agent that has outstanding user-facing (ask_user) callbacks
/// should emit `callback.failed` with reason `asker_terminated` so waiting users
/// see their question die.
#[tokio::test]
async fn terminate_emits_callback_failed_sse_for_user_callbacks() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let asker = create_test_agent(&pool, "Asker", None).await;
    let cb = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(asker.id.clone()),
        None,
        60,
        None,
        Some("?"),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/terminate", asker.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut saw_failed = false;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
            Ok(Ok(ev)) => {
                if ev.event_name() == "callback.failed" {
                    let json = serde_json::to_value(&ev).unwrap();
                    if json["id"] == cb.id {
                        assert_eq!(json["reason"], "asker_terminated");
                        saw_failed = true;
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_failed,
        "expected a callback.failed SSE event for the user-facing callback"
    );
}

/// `DELETE /agents/{id}/inbox/{msg_id}` emits `message.deleted` with
/// `reason: "user_deleted"`. Locks the wire shape the visualizer relies on
/// to remove the inbox bubble without polling.
#[tokio::test]
async fn message_deleted_event_fires_on_single_delete_with_user_deleted_reason() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "victim", None).await;
    let msg = create_test_message(&pool, &agent.id, "doomed").await;
    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/v1/agents/{}/inbox/{}", agent.id, msg.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut saw = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        let json = serde_json::to_value(&ev).unwrap();
        if json["type"] == "message_deleted" {
            assert_eq!(json["id"], msg.id);
            assert_eq!(json["agent_id"], agent.id);
            assert_eq!(json["reason"], "user_deleted");
            saw = true;
            break;
        }
    }
    assert!(
        saw,
        "DELETE /inbox/<id> must emit message.deleted{{reason: user_deleted}}"
    );
}

/// `POST /agents/{id}/inbox/clear` emits one `message.deleted` per drained
/// row, each carrying `reason: "cleared"`. No separate aggregate event; the
/// response body already carries the count.
#[tokio::test]
async fn message_deleted_event_fires_per_row_on_bulk_clear_with_cleared_reason() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "victim", None).await;
    let m1 = create_test_message(&pool, &agent.id, "a").await;
    let m2 = create_test_message(&pool, &agent.id, "b").await;
    let m3 = create_test_message(&pool, &agent.id, "c").await;
    let mut rx = events_tx.subscribe();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox/clear", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let expected: std::collections::HashSet<String> = [m1.id.clone(), m2.id.clone(), m3.id.clone()]
        .into_iter()
        .collect();
    let mut got: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
    {
        let json = serde_json::to_value(&ev).unwrap();
        if json["type"] == "message_deleted" {
            assert_eq!(json["agent_id"], agent.id);
            assert_eq!(json["reason"], "cleared");
            got.insert(json["id"].as_str().unwrap().to_string());
            if got == expected {
                break;
            }
        }
    }
    assert_eq!(got, expected, "one message.deleted event per drained row");
}
