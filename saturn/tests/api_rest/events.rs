use crate::common::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use saturn::db::{self, MessageSender};
use saturn::events::{emit, SystemEvent};
use serde_json::{json, Value};
use tokio::sync::broadcast::Receiver;
use tower::ServiceExt;

/// Opens `GET /events`; the body is an endless stream, so it is not collected.
async fn connect_sse(app: &axum::Router, cookie: &str) -> axum::response::Response {
    let request = Request::builder()
        .uri("/api/v1/events")
        .header("Cookie", cookie)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

/// Parse SSE lines from raw bytes into (event_name, data) pairs.
fn parse_sse_events(bytes: &[u8]) -> Vec<(String, Value)> {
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
    if !current_event.is_empty() && !current_data.is_empty() {
        if let Ok(value) = serde_json::from_str(&current_data) {
            events.push((current_event.clone(), value));
        }
    }

    events
}

/// Every event already emitted, as `(event_name, wire JSON)`; handlers emit
/// before they respond, so no wait is needed.
fn emitted(rx: &mut Receiver<SystemEvent>) -> Vec<(&'static str, Value)> {
    drain(rx)
        .into_iter()
        .map(|ev| (ev.event_name(), serde_json::to_value(&ev).unwrap()))
        .collect()
}

#[tokio::test]
async fn sse_content_type() {
    let (app, _pool, _events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let resp = connect_sse(&app, &api.cookie).await;

    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp.headers()["content-type"].to_str().unwrap();
    assert!(
        ct.contains("text/event-stream"),
        "content-type should be text/event-stream, got {ct}"
    );
}

#[tokio::test]
async fn inbox_and_priority_posts_emit_message_sent() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "SSE Agent", None).await;

    for (route, urgency) in [("inbox", "normal"), ("priority", "priority")] {
        let mut rx = events_tx.subscribe();
        let uri = format!("/api/v1/agents/{}/{route}", agent.id);
        api.post(&uri, json!({"payload": "hello sse"}))
            .await
            .is(StatusCode::CREATED);

        let (name, json) = emitted(&mut rx)
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("{route}: no event emitted before the response"));
        assert_eq!(name, "message.sent", "{route}");
        assert_eq!(json["type"], "message_sent", "{route}");
        assert_eq!(json["to"], agent.id, "{route}");
        assert_eq!(json["msg_type"], "standard", "{route}");
        assert_eq!(json["urgency"], urgency, "{route}");
    }
}

#[tokio::test]
async fn sse_receives_agent_terminated() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "Doomed SSE Agent", None).await;
    let mut rx = events_tx.subscribe();

    let uri = format!("/api/v1/agents/{}/terminate", agent.id);
    api.call(axum::http::Method::POST, &uri, None).await.ok();

    let mut events = emitted(&mut rx).into_iter();
    // terminate emits status_changed("terminated") before agent.terminated.
    let (first, first_json) = events.next().expect("no agent.status_changed emitted");
    assert_eq!(first, "agent.status_changed");
    assert_eq!(first_json["id"], agent.id);
    assert_eq!(first_json["status"], "terminated");
    let (second, second_json) = events.next().expect("no agent.terminated emitted");
    assert_eq!(second, "agent.terminated");
    assert_eq!(second_json["type"], "agent_terminated");
    assert_eq!(second_json["id"], agent.id);
    assert_eq!(second_json["reason"], "forced");
}

/// `emit` keeps `agent.ask_user`'s `purpose` on the broadcast channel.
#[tokio::test]
async fn agent_ask_user_purpose_round_trips_through_broadcast_channel() {
    let (_app, _pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let purpose = db::CredentialPurpose::Integration.as_str().to_string();
    let event = SystemEvent::AgentAskUser {
        agent_id: "agt-1".to_string(),
        agent_title: "Test".to_string(),
        callback_id: "cb-1".to_string(),
        question: "Provide the credential".to_string(),
        options: vec![],
        sub_questions: vec![],
        target_user: None,
        purpose: Some(purpose),
    };
    emit(&events_tx, event);

    match drain(&mut rx).remove(0) {
        SystemEvent::AgentAskUser { purpose, .. } => {
            assert_eq!(purpose.as_deref(), Some("integration_credential"));
        }
        other => panic!("expected AgentAskUser, got {:?}", other.event_name()),
    }
}

/// `CallbackFulfilled` carries `response` + the original `options` so the
/// visualizer's Asked tab can render the answer, not just timing.
#[tokio::test]
async fn callback_fulfilled_carries_response_and_options() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "asker_user").await;
    let agent = create_test_agent(&pool, "Asker", None).await;
    let options = ["alpha".to_string(), "bravo".to_string()];
    let asker = MessageSender::Agent(agent.id.clone());
    let cb = db::NewCallback {
        question: Some("pick one"),
        options: Some(&options),
        ..db::NewCallback::new(&asker, None, 3600)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();

    let uri = format!("/api/v1/agents/{}/inbox", agent.id);
    api.post(&uri, json!({ "payload": "alpha", "callback_id": cb.id }))
        .await
        .is(StatusCode::CREATED);

    let fulfilled = drain(&mut rx).into_iter().find_map(|ev| match ev {
        SystemEvent::CallbackFulfilled {
            id,
            response,
            options,
        } if id == cb.id => Some((response, options)),
        _ => None,
    });
    let (response, options) =
        fulfilled.expect("CallbackFulfilled must fire for the fulfilled callback");
    assert_eq!(response, "alpha", "response field must carry the answer");
    assert_eq!(options, vec!["alpha".to_string(), "bravo".to_string()]);

    assert_eq!(
        callback_row(&pool, &cb.id)
            .await
            .response_payload
            .as_deref(),
        Some("alpha"),
        "response_payload column must be populated regardless of asker kind"
    );
}

/// One emit reaches both an open SSE stream and another subscriber.
#[tokio::test]
async fn sse_stream_delivers_events_to_every_client() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "Stream Agent", None).await;
    let resp = connect_sse(&app, &api.cookie).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut other = events_tx.subscribe();

    let spawned = SystemEvent::AgentSpawned {
        id: agent.id.clone(),
        parent_id: None,
        title: agent.title.clone(),
        role: agent.role.clone(),
        ephemeral_parent_id: None,
        avatar_path: None,
    };
    emit(&events_tx, spawned);

    let mut body = resp.into_body();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
        .await
        .expect("Should receive SSE frame within timeout")
        .expect("Frame should not be None")
        .unwrap();
    let events = parse_sse_events(&frame.into_data().unwrap());
    assert!(!events.is_empty(), "Should have at least one SSE event");
    assert_eq!(events[0].0, "agent.spawned");
    assert_eq!(events[0].1["id"], agent.id);
    assert_eq!(emitted(&mut other)[0].0, "agent.spawned");
}

/// Terminating an agent fires `callback.failed` per obligation it owes
/// (`responder_terminated`) and per ask_user it is waiting on
/// (`asker_terminated`), so the visualizer sees the flip live.
#[tokio::test]
async fn terminate_emits_callback_failed_sse() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let asker = create_test_agent(&pool, "Asker", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;
    let obligation = create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let user_facing = MessageSender::Agent(asker.id.clone());
    let user_facing = ask_callback(&pool, &user_facing, None, 60, "?").await;

    for (terminated, cb, reason) in [
        (&responder, obligation, "responder_terminated"),
        (&asker, user_facing, "asker_terminated"),
    ] {
        let mut rx = events_tx.subscribe();
        let uri = format!("/api/v1/agents/{}/terminate", terminated.id);
        api.call(axum::http::Method::POST, &uri, None).await.ok();

        let failed = emitted(&mut rx)
            .into_iter()
            .find(|(name, json)| *name == "callback.failed" && json["id"] == cb.id);
        let (_, json) = failed.unwrap_or_else(|| panic!("no callback.failed for {reason}"));
        assert_eq!(json["reason"], reason);
    }
}

/// `DELETE /inbox/{id}` emits `message.deleted{reason:"user_deleted"}`;
/// `POST /inbox/clear` emits one `message.deleted{reason:"cleared"}` per
/// drained row and no aggregate event.
#[tokio::test]
async fn message_deleted_event_per_row_with_reason() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "victim", None).await;
    let doomed = create_test_message(&pool, &agent.id, "doomed").await;
    let inbox = format!("/api/v1/agents/{}/inbox", agent.id);

    let mut rx = events_tx.subscribe();
    api.delete(&format!("{inbox}/{}", doomed.id)).await.ok();
    let deleted: Vec<Value> = emitted(&mut rx)
        .into_iter()
        .filter(|(_, json)| json["type"] == "message_deleted")
        .map(|(_, json)| json)
        .collect();
    assert_eq!(deleted.len(), 1, "one message.deleted for a single delete");
    assert_eq!(deleted[0]["id"], doomed.id);
    assert_eq!(deleted[0]["agent_id"], agent.id);
    assert_eq!(deleted[0]["reason"], "user_deleted");

    let mut expected = std::collections::HashSet::new();
    for payload in ["a", "b", "c"] {
        expected.insert(create_test_message(&pool, &agent.id, payload).await.id);
    }
    let mut rx = events_tx.subscribe();
    let clear = format!("{inbox}/clear");
    api.call(axum::http::Method::POST, &clear, None).await.ok();
    let mut got = std::collections::HashSet::new();
    for (_, json) in emitted(&mut rx) {
        if json["type"] == "message_deleted" {
            assert_eq!(json["agent_id"], agent.id);
            assert_eq!(json["reason"], "cleared");
            assert!(got.insert(json["id"].as_str().unwrap().to_string()));
        }
    }
    assert_eq!(got, expected, "one message.deleted event per drained row");
}
