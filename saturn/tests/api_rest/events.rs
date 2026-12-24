use crate::common::*;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use saturn::db::{self, MessageSender};
use saturn::events::{emit, SystemEvent};
use serde_json::{json, Value};
use tokio::sync::broadcast::Receiver;
use tower::ServiceExt;

/// Every event already emitted, as `(event_name, wire JSON)`; handlers emit
/// before they respond, so no wait is needed.
fn emitted(rx: &mut Receiver<SystemEvent>) -> Vec<(&'static str, Value)> {
    drain(rx)
        .into_iter()
        .map(|ev| (ev.event_name(), serde_json::to_value(&ev).unwrap()))
        .collect()
}

fn status_changed(id: &str, status: db::AgentStatus) -> SystemEvent {
    SystemEvent::status_changed(id, status)
}

fn chunk(agent_id: &str, content: &str) -> SystemEvent {
    SystemEvent::AgentStreamChunk {
        agent_id: agent_id.into(),
        content: content.into(),
    }
}

fn details(agent_id: &str) -> [SystemEvent; 4] {
    let id = || agent_id.to_string();
    [
        chunk(agent_id, "text"),
        SystemEvent::AgentReasoningChunk {
            agent_id: id(),
            content: "why".into(),
        },
        SystemEvent::AgentStreamEnd { agent_id: id() },
        SystemEvent::AgentHistoryUpdated {
            agent_id: id(),
            entry: json!({"seq": 1}),
        },
    ]
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn the_stream_opens_with_a_reset_and_keeps_an_idle_connection_alive() {
    let (app, _pool, _events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let request = get_req("/api/v1/events", &api.cookie);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["cache-control"], "no-cache");
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(first.starts_with(b"event: stream.reset\ndata: {"));
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let idle = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(&idle[..], b":\n\n");
    assert_eq!(start.elapsed().as_secs(), 15);
}

#[tokio::test]
async fn detail_events_reach_only_subscribed_connections() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let id = create_test_agent(&pool, "Watched", None).await.id;
    let other = create_test_agent(&pool, "Unwatched", None).await.id;
    let mut plain = SseClient::open(&api).await;
    let mut watching = SseClient::open(&api).await;
    let reply = watching.subscribe(&[&id, "missing", &id]).await;
    assert_eq!(reply.header("cache-control"), "no-store");
    assert_eq!(
        reply.ok(),
        json!({"agent_ids": [id]}),
        "unknown ids are omitted"
    );
    assert_eq!(
        watching.next_named("agent.stream_snapshot").await,
        json!({"type": "agent_stream_snapshot", "agent_id": id, "content": "", "reasoning": ""})
    );

    emit(&events, status_changed(&id, db::AgentStatus::Executing));
    for event in details(&id).into_iter().chain(details(&other)) {
        emit(&events, event);
    }
    for event in details("missing") {
        emit(&events, event);
    }
    emit(&events, status_changed(&id, db::AgentStatus::Idle));

    let global = ["agent_status_changed", "agent_status_changed"];
    assert_eq!(types(&plain.drain()), global);
    let seen = watching.drain();
    assert_eq!(
        types(&seen),
        [
            "agent_status_changed",
            "agent_stream_chunk",
            "agent_reasoning_chunk",
            "agent_stream_end",
            "agent_history_updated",
            "agent_status_changed",
        ]
    );
    assert!(seen[1..5].iter().all(|event| event["agent_id"] == id));

    watching.subscribe(&[]).await.ok();
    emit(&events, chunk(&id, "unsubscribed"));
    assert!(watching.drain().is_empty());

    let uri = format!("/api/v1/agents/{id}/terminate");
    api.call(axum::http::Method::POST, &uri, None).await.ok();
    let reply = watching.subscribe(&[&id]).await.ok();
    assert_eq!(reply, json!({"agent_ids": [id]}), "in any status");
}

/// Every refused request leaves the connection's set as it was.
#[tokio::test]
async fn subscription_requests_are_bounded_ordered_and_owned() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let stranger = Api::login(&app, "stranger").await;
    let mut ids = Vec::new();
    for n in 0..17 {
        ids.push(
            create_test_agent(&pool, &format!("agent-{n}"), None)
                .await
                .id,
        );
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut client = SseClient::open(&api).await;
    let connection = client.connection_id.clone();
    let mut duplicated = ids[..16].to_vec();
    duplicated.extend(&ids[..3]);
    let accepted = put_subscriptions(&api, &connection, 5, &duplicated).await;
    assert_eq!(accepted.ok()["agent_ids"].as_array().unwrap().len(), 16);
    assert_eq!(client.drain().len(), 16, "one snapshot per agent");

    let (bad, missing) = (StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND);
    put_subscriptions(&api, &connection, 6, &ids)
        .await
        .code(bad, "too_many_agents");
    for revision in [0, 4, 5] {
        put_subscriptions(&api, &connection, revision, &[])
            .await
            .code(StatusCode::CONFLICT, "stale_revision");
    }
    put_subscriptions(&stranger, &connection, 6, &[])
        .await
        .code(missing, "connection_not_found");
    put_subscriptions(&api, "unknown", 6, &[])
        .await
        .code(missing, "connection_not_found");
    let uri = "/api/v1/events/subscriptions";
    let valid = json!({"connection_id": connection, "revision": 6, "agent_ids": []});
    for (field, value) in [
        ("agent_ids", json!([""])),
        ("agent_ids", json!(["é".repeat(65)])),
        ("agent_ids", Value::Null),
        ("connection_id", Value::Null),
        ("revision", json!("6")),
        ("revision", json!(-1)),
        ("extra", json!(1)),
    ] {
        let mut body = valid.clone();
        body[field] = value;
        api.put(uri, body).await.code(bad, "invalid_request");
    }
    Api::anon(&app)
        .put(uri, valid.clone())
        .await
        .is(StatusCode::UNAUTHORIZED);

    for id in &ids {
        emit(&events, chunk(id, "x"));
    }
    assert_eq!(client.drain().len(), 16, "the first set still stands");
    api.put(uri, valid.clone()).await.ok();
    emit(&events, chunk(ids[0], "x"));
    assert!(client.drain().is_empty());
    drop(client);
    let mut closed = valid;
    closed["revision"] = json!(7);
    api.put(uri, closed)
        .await
        .code(missing, "connection_not_found");
}

#[tokio::test]
async fn a_lagged_connection_is_reset_in_band_and_can_subscribe_again() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let id = create_test_agent(&pool, "Watched", None).await.id;
    let mut client = SseClient::open(&api).await;
    client.subscribe(&[&id]).await.ok();
    client.next_named("agent.stream_snapshot").await;
    for _ in 0..4097 {
        emit(&events, status_changed(&id, db::AgentStatus::Executing));
    }
    emit(&events, chunk(&id, "lost"));
    let reset = json!({"type": "stream_reset", "connection_id": client.connection_id,
        "reason": "lagged"});
    assert_eq!(client.drain(), [reset]);

    client.subscribe(&[&id]).await.ok();
    emit(&events, chunk(&id, " live"));
    let snapshot = client.next_named("agent.stream_snapshot").await;
    assert_eq!(snapshot["content"], "lost");
    let live = client.next_named("agent.stream_chunk").await;
    assert_eq!(live["content"], " live");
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

/// One emit reaches every open stream and the in-process receivers.
#[tokio::test]
async fn sse_stream_delivers_events_to_every_client() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "Stream Agent", None).await;
    let mut clients = [SseClient::open(&api).await, SseClient::open(&api).await];
    let mut in_process = events_tx.subscribe();

    emit(&events_tx, SystemEvent::agent_spawned(&agent));

    for client in &mut clients {
        let (name, event) = client.next_frame().await;
        assert_eq!(name, "agent.spawned");
        assert_eq!(event["id"], agent.id);
    }
    assert_eq!(emitted(&mut in_process)[0].0, "agent.spawned");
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
