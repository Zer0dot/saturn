use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::config::Config;
use tower::ServiceExt;

#[tokio::test]
async fn list_agents_empty() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn list_agents_filters() {
    let (app, pool, cookie) = test_app_authed().await;
    let a1 = create_test_agent(&pool, "Agent A", None).await;
    let a2 = create_test_agent(&pool, "Agent B", None).await;

    saturn::db::transition_agent_status(
        &pool,
        &a2.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents?status=idle")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let agents = body.as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["id"], a1.id);
}

#[tokio::test]
async fn list_agents_invalid_status() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents?status=bogus")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_status");
}

#[tokio::test]
async fn get_agent_found() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Test Agent", Some("researcher")).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["id"], agent.id);
    assert_eq!(body["title"], "Test Agent");
    assert_eq!(body["role"], "researcher");
    assert_eq!(body["status"], "idle");
}

#[tokio::test]
async fn get_agent_not_found() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents/nonexistent-id")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn terminate_agent_success() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Doomed Agent", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/terminate", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["terminated"], true);
}

#[tokio::test]
async fn terminate_already_terminated() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Already Done", None).await;
    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/terminate", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "already_terminated");
}

#[tokio::test]
async fn terminate_not_found() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents/nonexistent-id/terminate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_inbox_empty() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Inbox Agent", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn get_inbox_with_messages() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Inbox Agent", None).await;
    create_test_message(&pool, &agent.id, "Hello 1").await;
    create_test_message(&pool, &agent.id, "Hello 2").await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn get_inbox_wire_shape_excludes_legacy_from_agent() {
    // Wire-shape pin: clients read `sender = {kind,id}`; no legacy `from_agent`.
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Inbox Agent", None).await;
    create_test_message(&pool, &agent.id, "hi").await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().expect("inbox response is an array");
    let row = arr
        .first()
        .expect("inbox has one message")
        .as_object()
        .unwrap();
    assert!(
        row.get("from_agent").is_none(),
        "legacy from_agent field must not appear on the Message wire shape"
    );
    assert!(
        row.contains_key("sender"),
        "wire shape must carry typed sender"
    );
    assert_eq!(row["sender"]["kind"], "system");
}

#[tokio::test]
async fn get_inbox_agent_not_found() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents/nonexistent/inbox")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn post_inbox_success() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Receiver", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload":"test message"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["to_agent"], agent.id);
    assert_eq!(body["payload"], "test message");
    assert_eq!(body["msg_type"], "standard");
}

#[tokio::test]
async fn post_inbox_not_found() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents/nonexistent/inbox")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload":"test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn post_inbox_terminated() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Dead Agent", None).await;
    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload":"test"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "agent_terminated");
}

#[tokio::test]
async fn post_priority_success() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Priority Agent", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/priority", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"payload":"urgent!"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["msg_type"], "standard");
    assert_eq!(body["urgency"], "priority");
    assert_eq!(body["payload"], "urgent!");
}

/// Pins the urgency clause in `list_ready_agents`: if it drifts,
/// workstreamed agents silently never wake on urgent traffic.
#[tokio::test]
async fn priority_message_bypasses_workstream_filter_in_list_ready_agents() {
    let pool = crate::common::test_pool().await;

    // `create_agent` hardcodes workstream=NULL; set the tag explicitly.
    let agent = create_test_agent(&pool, "WorkstreamedAgent", None).await;
    saturn::db::set_agent_workstream(&pool, &agent.id, Some("alpha"))
        .await
        .unwrap();

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &agent.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None, // no workstream tag → does not match 'alpha'
        "standard out-of-stream",
        None,
        None,
    )
    .await
    .unwrap();
    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert!(
        !ready.iter().any(|r| r.agent.id == agent.id),
        "Standard out-of-workstream message must NOT make a workstreamed agent ready"
    );

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &agent.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Priority,
        None,
        "priority out-of-stream",
        None,
        None,
    )
    .await
    .unwrap();
    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|r| r.agent.id == agent.id),
        "urgent message must bypass workstream filter — `list_ready_agents` must test m.urgency"
    );
}

/// Pins the class-bypass mirror with `get_next_message`: a callback_request
/// carries the sender's workstream, so an out-of-stream one must still make
/// a workstreamed recipient ready — else asks sit undispatched forever.
#[tokio::test]
async fn out_of_stream_callback_request_makes_workstreamed_agent_ready() {
    let pool = crate::common::test_pool().await;
    let agent = create_test_agent(&pool, "WorkstreamedAskee", None).await;
    saturn::db::set_agent_workstream(&pool, &agent.id, Some("alpha"))
        .await
        .unwrap();

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &agent.id,
        saturn::db::MessageType::CallbackRequest,
        saturn::db::Urgency::Normal,
        Some("beta"), // sender's workstream ≠ recipient's
        "please answer",
        None,
        None,
    )
    .await
    .unwrap();

    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|r| r.agent.id == agent.id),
        "out-of-stream callback_request must make a workstreamed agent ready"
    );
}

/// Pins the flags + ordering `select_dispatch_batch` relies on: user-sent
/// priority sets `user_priority` and sorts first; agent priority sets only
/// `urgent`; the sender check must read m.sender_kind, not the msg class.
#[tokio::test]
async fn list_ready_agents_flags_user_priority_and_orders_it_first() {
    let pool = crate::common::test_pool().await;
    let normal = create_test_agent(&pool, "NormalReady", None).await;
    let agent_urgent = create_test_agent(&pool, "AgentUrgent", None).await;
    let user_urgent = create_test_agent(&pool, "UserUrgent", None).await;
    let user_normal = create_test_agent(&pool, "UserNormal", None).await;
    let user = saturn::db::create_user(&pool, "alice").await.unwrap();

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &normal.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "plain work",
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(normal.id.clone()),
        &agent_urgent.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Priority,
        None,
        "agent urgent",
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::User(user.id.clone()),
        &user_urgent.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Priority,
        None,
        "user urgent",
        None,
        None,
    )
    .await
    .unwrap();

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::User(user.id.clone()),
        &user_normal.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "user normal",
        None,
        None,
    )
    .await
    .unwrap();

    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert_eq!(ready.len(), 4);
    // Flag tiers are strict; normal-tier agents tie on second-precision
    // created_at, so assert the prefix order and per-agent flags by lookup.
    assert_eq!(ready[0].agent.id, user_urgent.id);
    assert_eq!(ready[1].agent.id, agent_urgent.id);
    let flags: std::collections::HashMap<&str, (bool, bool)> = ready
        .iter()
        .map(|r| (r.agent.id.as_str(), (r.user_priority, r.urgent)))
        .collect();
    assert_eq!(flags[user_urgent.id.as_str()], (true, true));
    assert_eq!(
        flags[agent_urgent.id.as_str()],
        (false, true),
        "agent priority must not set user_priority — sender check must read sender_kind"
    );
    assert_eq!(flags[normal.id.as_str()], (false, false));
    assert_eq!(
        flags[user_normal.id.as_str()],
        (false, false),
        "user NORMAL must not set user_priority — sender check must pair with urgency"
    );
}

#[tokio::test]
async fn get_outbox() {
    let (app, pool, cookie) = test_app_authed().await;
    let sender = create_test_agent(&pool, "Sender", None).await;
    let receiver = create_test_agent(&pool, "Receiver", None).await;

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(sender.id.clone()),
        &receiver.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "outbox msg 1",
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(sender.id.clone()),
        &receiver.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "outbox msg 2",
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/outbox", sender.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn delete_message_success() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Delete Agent", None).await;
    let msg = create_test_message(&pool, &agent.id, "to delete").await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri(format!("/api/v1/agents/{}/inbox/{}", agent.id, msg.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["deleted"], true);
}

#[tokio::test]
async fn delete_message_wrong_agent() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent_a = create_test_agent(&pool, "Agent A", None).await;
    let agent_b = create_test_agent(&pool, "Agent B", None).await;
    let msg = create_test_message(&pool, &agent_a.id, "belongs to A").await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri(format!("/api/v1/agents/{}/inbox/{}", agent_b.id, msg.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "wrong_agent");
}

#[tokio::test]
async fn delete_message_already_processed() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Processed Agent", None).await;
    let msg = create_test_message(&pool, &agent.id, "already done").await;
    saturn::db::mark_message_processed(&pool, &msg.id)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri(format!("/api/v1/agents/{}/inbox/{}", agent.id, msg.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "already_processed");
}

#[tokio::test]
async fn get_callbacks_empty() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "CB Agent", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/callbacks", agent.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["obligations"], serde_json::json!([]));
    assert_eq!(body["awaiting"], serde_json::json!([]));
}

#[tokio::test]
async fn get_callbacks_with_data() {
    let (app, pool, cookie) = test_app_authed().await;
    let requester = create_test_agent(&pool, "Requester", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;

    // Requester waits; responder must fulfill.
    create_test_callback(&pool, &requester.id, Some(&responder.id), 120).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/callbacks", responder.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["obligations"].as_array().unwrap().len(), 1);
    assert_eq!(body["awaiting"], serde_json::json!([]));
}

/// Per-agent callbacks must carry `purpose`, same shape as `/callbacks/pending`.
#[tokio::test]
async fn get_callbacks_endpoint_carries_purpose_for_credential_callbacks() {
    let (app, pool, cookie) = test_app_authed().await;
    let requester = create_test_agent(&pool, "Requester", None).await;

    // User-facing credential callback (to_agent=None, purpose set) → awaiting.
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(requester.id.clone()),
        None,
        3600,
        None,
        Some("Paste the credential"),
        None,
        None,
        Some(saturn::db::CredentialPurpose::Integration.as_str()),
        Some("int-id-here"),
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri(format!("/api/v1/agents/{}/callbacks", requester.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let awaiting = body["awaiting"].as_array().unwrap();
    assert_eq!(
        awaiting.len(),
        1,
        "credential callback should appear in awaiting"
    );
    assert_eq!(awaiting[0]["purpose"], "integration_credential");
    assert!(
        awaiting[0].as_object().unwrap().contains_key("purpose"),
        "purpose key must always be present on the Callback wire shape"
    );

    // Wire-shape pin: `asker = {kind,id}` only; no legacy from_agent/from_user_id.
    assert_eq!(awaiting[0]["asker"]["kind"], "agent");
    assert_eq!(awaiting[0]["asker"]["id"], requester.id);
    assert!(
        awaiting[0].as_object().unwrap().get("from_agent").is_none(),
        "legacy from_agent field must not appear on the Callback wire shape"
    );
    assert!(
        awaiting[0]
            .as_object()
            .unwrap()
            .get("from_user_id")
            .is_none(),
        "legacy from_user_id field must not appear on the Callback wire shape"
    );
}

#[tokio::test]
async fn get_callbacks_not_found() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/agents/nonexistent/callbacks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_workstreams_empty() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/workstreams")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn list_workstreams_with_data() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Backend Dev", None).await;
    saturn::db::set_agent_workstream(&pool, &agent.id, Some("backend"))
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/workstreams")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let ws = body.as_array().unwrap();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0]["id"], "backend");
    assert_eq!(ws[0]["agent_count"], 1);
}

#[tokio::test]
async fn get_workstream_agents() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Frontend Dev", None).await;
    saturn::db::set_agent_workstream(&pool, &agent.id, Some("frontend"))
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/workstreams/frontend/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let agents = body.as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["id"], agent.id);
}

#[tokio::test]
async fn graph_empty() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["nodes"], serde_json::json!([]));
    assert_eq!(body["edges"], serde_json::json!([]));
}

#[tokio::test]
async fn graph_with_agents() {
    let (app, pool, cookie) = test_app_authed().await;
    let a1 = create_test_agent(&pool, "Node A", None).await;
    let a2 = create_test_agent(&pool, "Node B", None).await;

    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(a1.id.clone()),
        &a2.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "hello from A",
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(a2.id.clone()),
        &a1.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "hello from B",
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let nodes = body["nodes"].as_array().unwrap();
    let edges = body["edges"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(edges.len(), 2); // A->B and B->A
                                // New liveness counters default to 0/match DB state.
    for edge in edges {
        assert!(edge["unprocessed_count"].is_number());
        assert_eq!(edge["pending_callback_count"], 0);
    }
}

/// Edges with unprocessed inbox messages report unprocessed_count > 0 so the
/// visualizer keeps them visible past its 15-min fade TTL.
#[tokio::test]
async fn graph_reports_unprocessed_count() {
    let (app, pool, cookie) = test_app_authed().await;
    let a1 = create_test_agent(&pool, "Sender", None).await;
    let a2 = create_test_agent(&pool, "Receiver", None).await;

    for _ in 0..3 {
        saturn::db::create_message(
            &pool,
            &saturn::db::MessageSender::Agent(a1.id.clone()),
            &a2.id,
            saturn::db::MessageType::Standard,
            saturn::db::Urgency::Normal,
            None,
            "work to do",
            None,
            None,
        )
        .await
        .unwrap();
    }

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let edges = body["edges"].as_array().unwrap();
    let edge = edges
        .iter()
        .find(|e| e["from"] == a1.id && e["to"] == a2.id)
        .expect("expected A->B edge");
    assert_eq!(edge["message_count"], 3);
    assert_eq!(edge["unprocessed_count"], 3);
    assert_eq!(edge["pending_callback_count"], 0);
}

/// An open agent-to-agent callback obligation surfaces as
/// pending_callback_count > 0 on the sender→receiver edge.
#[tokio::test]
async fn graph_reports_pending_callback_count() {
    let (app, pool, cookie) = test_app_authed().await;
    let asker = create_test_agent(&pool, "Asker", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;

    // The graph's edges are keyed off messages, so send one to seed the edge.
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(asker.id.clone()),
        &responder.id,
        saturn::db::MessageType::CallbackRequest,
        saturn::db::Urgency::Normal,
        None,
        "please do the thing",
        None,
        None,
    )
    .await
    .unwrap();
    create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let edges = body["edges"].as_array().unwrap();
    let edge = edges
        .iter()
        .find(|e| e["from"] == asker.id && e["to"] == responder.id)
        .expect("expected asker->responder edge");
    assert_eq!(edge["pending_callback_count"], 1);
}

/// User-facing (ask_user) callbacks must not contribute to agent-agent edge
/// counters — they live outside the agent graph.
#[tokio::test]
async fn graph_ignores_user_facing_callbacks() {
    let (app, pool, cookie) = test_app_authed().await;
    let asker = create_test_agent(&pool, "UserAsker", None).await;
    // Seed the graph with at least one edge for deterministic inspection.
    let other = create_test_agent(&pool, "Other", None).await;
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(asker.id.clone()),
        &other.id,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "hi",
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(asker.id.clone()),
        None,
        60,
        None,
        Some("?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    let edges = body["edges"].as_array().unwrap();
    for edge in edges {
        assert_eq!(
            edge["pending_callback_count"], 0,
            "user-facing callback must not surface on agent-agent edges"
        );
    }
}

#[tokio::test]
async fn serve_file_success() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("test.png");
    std::fs::write(&file_path, b"fake png data").unwrap();

    let mut config = Config::default();
    config.uploads.dir = dir.path().to_string_lossy().to_string();
    let (app, _pool) = test_app_with_config(config).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/files/test.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        content_type.contains("image/png"),
        "expected image/png, got {}",
        content_type
    );

    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"fake png data");
}

#[tokio::test]
async fn serve_file_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.uploads.dir = dir.path().to_string_lossy().to_string();
    let (app, _pool) = test_app_with_config(config).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/files/nonexistent.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn serve_file_path_traversal() {
    let dir = tempfile::tempdir().unwrap();
    // Create a file outside the upload dir to prove we can't reach it
    let outside_file = dir.path().parent().unwrap().join("secret.txt");
    std::fs::write(&outside_file, b"secret").unwrap();

    let mut config = Config::default();
    config.uploads.dir = dir.path().to_string_lossy().to_string();
    let (app, _pool) = test_app_with_config(config).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/files/../secret.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(
        resp.status() == StatusCode::FORBIDDEN || resp.status() == StatusCode::NOT_FOUND,
        "expected 403 or 404, got {}",
        resp.status()
    );

    let _ = std::fs::remove_file(outside_file);
}

#[tokio::test]
async fn ask_user_callback_response() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;

    // Create a user-facing callback (to_agent=None)
    let callback = create_test_callback(&pool, &agent.id, None, 3600).await;

    let body = serde_json::json!({
        "payload": "Option A",
        "callback_id": callback.id
    });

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
    let msg = body_json(resp).await;
    assert_eq!(msg["msg_type"], "callback_response");
    assert_eq!(msg["payload"], "Option A");
    assert_eq!(msg["callback_id"], callback.id);

    let cb = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cb.status, saturn::db::CallbackStatus::Fulfilled);
}

/// A user's answer to an `ask_user` callback must be framed with the
/// original question/options — the agent shouldn't need prior tool_call
/// history (which compaction can erase) to know which ask was answered.
#[tokio::test]
async fn ask_user_response_is_framed_with_question_and_options() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let callback = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Which database?"),
        Some(&["postgres".to_string(), "sqlite".to_string()]),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "postgres", "callback_id": callback.id });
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
    let msg = body_json(resp).await;
    let payload = msg["payload"].as_str().unwrap();
    assert!(
        payload.contains("Question: Which database?"),
        "stored payload must include the original question, got: {payload}"
    );
    assert!(
        payload.contains("Options: postgres, sqlite"),
        "stored payload must include the original options, got: {payload}"
    );
    assert!(
        payload.contains("Answer: postgres"),
        "stored payload must include the user's answer, got: {payload}"
    );
}

/// A batched `ask_user` (2+ questions on one callback) is answered at once:
/// the user's single JSON array payload is framed into ONE CallbackResponse
/// pairing every question to its answer, with per-question options preserved.
#[tokio::test]
async fn batched_ask_user_response_pairs_each_question_to_its_answer() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let subs = vec![
        saturn::db::SubQuestion {
            question: "Which database?".to_string(),
            options: vec!["postgres".to_string(), "sqlite".to_string()],
        },
        saturn::db::SubQuestion {
            question: "Deploy now?".to_string(),
            options: vec![],
        },
    ];
    let callback = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        // Batched: scalar question/options are NULL; sub_questions carries the set.
        None,
        None,
        Some(&subs),
        None,
        None,
    )
    .await
    .unwrap();

    // One callback for two questions.
    let reread = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reread.sub_questions.as_ref().map(|s| s.len()), Some(2));
    assert_eq!(reread.kind, saturn::db::CallbackKind::Ask);

    let answer_payload = serde_json::json!([
        { "question": "Which database?", "answer": "postgres" },
        { "question": "Deploy now?", "answer": "Yes, ship it" },
    ])
    .to_string();
    let body = serde_json::json!({ "payload": answer_payload, "callback_id": callback.id });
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
    let msg = body_json(resp).await;
    // ONE combined response message carries every Q→A pair.
    assert_eq!(msg["msg_type"], "callback_response");
    let payload = msg["payload"].as_str().unwrap();
    assert!(
        payload.contains("Question: Which database?") && payload.contains("Answer: postgres"),
        "combined response must pair Q1 to its answer, got: {payload}"
    );
    assert!(
        payload.contains("Options: postgres, sqlite"),
        "per-question options must survive into the combined response, got: {payload}"
    );
    assert!(
        payload.contains("Question: Deploy now?") && payload.contains("Answer: Yes, ship it"),
        "combined response must pair Q2 to its answer, got: {payload}"
    );

    // The callback is now fulfilled (answered as one unit, not per-question).
    let after = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, saturn::db::CallbackStatus::Fulfilled);
}

/// No question stored on the callback (agent-to-agent, or legacy ask_user
/// without question metadata) → payload passes through untouched.
#[tokio::test]
async fn callback_response_without_question_passes_through_unframed() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let callback = create_test_callback(&pool, &agent.id, None, 3600).await;

    let body = serde_json::json!({ "payload": "raw answer", "callback_id": callback.id });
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
    let msg = body_json(resp).await;
    assert_eq!(msg["payload"], "raw answer");
}

#[tokio::test]
async fn ask_user_callback_already_fulfilled() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let callback = create_test_callback(&pool, &agent.id, None, 3600).await;
    saturn::db::fulfill_callback(&pool, &callback.id)
        .await
        .unwrap();

    let body = serde_json::json!({
        "payload": "late answer",
        "callback_id": callback.id
    });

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

    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn ask_user_callback_wrong_agent() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent_a = create_test_agent(&pool, "Agent A", None).await;
    let agent_b = create_test_agent(&pool, "Agent B", None).await;

    // Callback belongs to agent A
    let callback = create_test_callback(&pool, &agent_a.id, None, 3600).await;

    let body = serde_json::json!({
        "payload": "answer",
        "callback_id": callback.id
    });

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent_b.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ask_user_callback_not_user_facing() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent_a = create_test_agent(&pool, "Agent A", None).await;
    let agent_b = create_test_agent(&pool, "Agent B", None).await;

    // Agent-to-agent callback (to_agent = agent_b)
    let callback = create_test_callback(&pool, &agent_a.id, Some(&agent_b.id), 120).await;

    let body = serde_json::json!({
        "payload": "answer",
        "callback_id": callback.id
    });

    // Must fail — the callback isn't user-facing.
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent_a.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_agent_via_api() {
    let (app, _pool, cookie) = test_app_authed().await;
    let body = serde_json::json!({
        "title": "API Agent",
        "system_prompt": "Be nice"
    });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = body_json(resp).await;
    assert_eq!(body["title"], "API Agent");
    assert_eq!(body["system_prompt"], "Be nice");
    assert_eq!(body["idle_timeout_secs"], 0);
    assert_eq!(body["status"], "idle");
    assert!(body["parent_id"].is_null());
}

#[tokio::test]
async fn update_agent_fields() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Original", None).await;

    let body = serde_json::json!({
        "title": "Updated",
        "system_prompt": "New prompt"
    });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["title"], "Updated");
    assert_eq!(body["system_prompt"], "New prompt");
    assert_eq!(body["status"], "idle");
}

#[tokio::test]
async fn update_terminated_agent_rejected() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Doomed", None).await;
    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let body = serde_json::json!({"title": "Nope"});
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "agent_terminated");
}

async fn put_agent_json(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{agent_id}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

async fn get_agent_json(app: &axum::Router, cookie: &str, agent_id: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .uri(format!("/api/v1/agents/{agent_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn update_agent_avatar_persists_and_returns() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Pictured", None).await;

    let body = put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "avatar_path": "data/uploads/abc123.png",
            "avatar_source_path": "data/uploads/def456.jpg",
            "avatar_transform": {"x": 12.5, "y": 40.0, "zoom": 2.0},
        }),
    )
    .await;
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["x"], 12.5);
    assert_eq!(body["avatar_transform"]["y"], 40.0);
    assert_eq!(body["avatar_transform"]["zoom"], 2.0);

    // Round-trips through the TEXT column, not just the response echo.
    let fetched = get_agent_json(&app, &cookie, &agent.id).await;
    assert_eq!(fetched["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(fetched["avatar_transform"]["zoom"], 2.0);
}

#[tokio::test]
async fn update_agent_avatar_omitted_fields_unchanged() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Keeper", None).await;

    put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "avatar_path": "data/uploads/abc123.png",
            "avatar_source_path": "data/uploads/def456.jpg",
            "avatar_transform": {"x": 0.0, "y": 0.0, "zoom": 1.0},
        }),
    )
    .await;

    // Absent avatar keys must not clear (absent != null).
    let body = put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"title": "Renamed"}),
    )
    .await;
    assert_eq!(body["title"], "Renamed");
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["zoom"], 1.0);
}

#[tokio::test]
async fn update_agent_avatar_null_clears() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Cleared", None).await;

    put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "avatar_path": "data/uploads/abc123.png",
            "avatar_source_path": "data/uploads/def456.jpg",
            "avatar_transform": {"x": 0.0, "y": 0.0, "zoom": 1.0},
        }),
    )
    .await;

    let body = put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "avatar_path": null,
            "avatar_source_path": null,
            "avatar_transform": null,
        }),
    )
    .await;
    assert!(body["avatar_path"].is_null());
    assert!(body["avatar_source_path"].is_null());
    assert!(body["avatar_transform"].is_null());

    let fetched = get_agent_json(&app, &cookie, &agent.id).await;
    assert!(fetched["avatar_path"].is_null());
    assert!(fetched["avatar_transform"].is_null());
}

#[tokio::test]
async fn update_agent_avatar_partial_and_mixed_updates() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Partial", None).await;

    put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "avatar_path": "data/uploads/abc123.png",
            "avatar_source_path": "data/uploads/def456.jpg",
            "avatar_transform": {"x": 1.0, "y": 2.0, "zoom": 1.0},
        }),
    )
    .await;

    // One avatar field alone: the other two stay untouched.
    let body = put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({"avatar_transform": {"x": 9.0, "y": 8.0, "zoom": 3.0}}),
    )
    .await;
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["zoom"], 3.0);

    // Mixed request: pins bind order across the plain + avatar SET chains.
    let body = put_agent_json(
        &app,
        &cookie,
        &agent.id,
        serde_json::json!({
            "title": "Partial2",
            "role": "mixer",
            "avatar_path": "data/uploads/new789.png",
        }),
    )
    .await;
    assert_eq!(body["title"], "Partial2");
    assert_eq!(body["role"], "mixer");
    assert_eq!(body["avatar_path"], "data/uploads/new789.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["x"], 9.0);
}

#[tokio::test]
async fn corrupt_avatar_transform_reads_as_null_not_error() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "Corrupt", None).await;

    sqlx::query("UPDATE agents SET avatar_transform = 'not json{' WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    // Tolerant parse: corrupt stored JSON must degrade to null, not 500.
    let fetched = get_agent_json(&app, &cookie, &agent.id).await;
    assert!(fetched["avatar_transform"].is_null());
}

#[tokio::test]
async fn graph_includes_avatar_path() {
    let (app, pool, cookie) = test_app_authed().await;
    let pictured = create_test_agent(&pool, "Pictured", None).await;
    let bare = create_test_agent(&pool, "Bare", None).await;

    put_agent_json(
        &app,
        &cookie,
        &pictured.id,
        serde_json::json!({
            "avatar_path": "data/uploads/abc123.png",
            "avatar_source_path": "data/uploads/def456.jpg",
            "avatar_transform": {"x": 0.0, "y": 0.0, "zoom": 1.0},
        }),
    )
    .await;

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/graph")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let nodes = body["nodes"].as_array().unwrap();
    let node = |id: &str| nodes.iter().find(|n| n["id"] == id).unwrap();
    assert_eq!(node(&pictured.id)["avatar_path"], "data/uploads/abc123.png");
    assert!(node(&bare.id)["avatar_path"].is_null());
}

#[tokio::test]
async fn login_creates_new_user() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"alice"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("set-cookie").is_some(),
        "login response must set a cookie"
    );
    let set_cookie = resp.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(set_cookie.contains("__Host-saturn_session="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));

    let body = body_json(resp).await;
    assert_eq!(body["display_name"], "alice");
    assert!(body["id"].is_string());
}

#[tokio::test]
async fn login_returns_existing_user() {
    let (app, _pool) = test_app().await;
    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"bob"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let first_id = body_json(first).await["id"].as_str().unwrap().to_string();

    let second = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"bob"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let second_id = body_json(second).await["id"].as_str().unwrap().to_string();

    assert_eq!(first_id, second_id);
}

#[tokio::test]
async fn login_trims_whitespace() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"   carol   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["display_name"], "carol");
}

#[tokio::test]
async fn login_rejects_empty_name() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_display_name");
}

#[tokio::test]
async fn login_rejects_too_long_name() {
    let (app, _pool) = test_app().await;
    let long_name = "a".repeat(65);
    let payload = format!(r#"{{"display_name":"{}"}}"#, long_name);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_display_name");
}

#[tokio::test]
async fn protected_endpoint_without_cookie_returns_401() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/agents")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unauthorized");
}

#[tokio::test]
async fn protected_endpoint_with_bogus_cookie_returns_401() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/agents")
                .header(
                    "Cookie",
                    "__Host-saturn_session=definitely-not-a-valid-signed-cookie",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_requires_auth() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn me_returns_current_user() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["display_name"], "test_user");
}

#[tokio::test]
async fn logout_clears_cookie() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/logout")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get("set-cookie")
        .expect("logout should emit a set-cookie")
        .to_str()
        .unwrap();
    assert!(set_cookie.contains("__Host-saturn_session="));
    // Removal cookie is empty-valued or has Max-Age=0 / past expiry.
    assert!(
        set_cookie.contains("Max-Age=0")
            || set_cookie.contains("expires=")
            || set_cookie.contains("__Host-saturn_session=;"),
        "expected removal semantics in set-cookie: {}",
        set_cookie
    );
}

#[tokio::test]
async fn list_users_returns_all_users() {
    let (app, _pool) = test_app().await;
    for name in ["alice", "bob", "carol"] {
        let body = format!(r#"{{"display_name":"{}"}}"#, name);
        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/login")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/users")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let users = body.as_array().unwrap();
    let names: Vec<&str> = users
        .iter()
        .map(|u| u["display_name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"alice"));
    assert!(names.contains(&"bob"));
    assert!(names.contains(&"carol"));
}

#[tokio::test]
async fn ask_user_callback_targeted_user_can_answer() {
    let (app, pool) = test_app().await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    let me_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_id = body_json(me_resp).await["id"].as_str().unwrap().to_string();

    let agent = create_test_agent(&pool, "Targeted Asker", None).await;

    // Create callback targeting alice specifically
    let callback = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        Some(&alice_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "alice's answer", "callback_id": callback.id });
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &alice_cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn ask_user_callback_wrong_user_rejected() {
    let (app, pool) = test_app().await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    let bob_cookie = make_test_cookie(&app, "bob").await.unwrap();

    let me_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_id = body_json(me_resp).await["id"].as_str().unwrap().to_string();

    let agent = create_test_agent(&pool, "Targeted Asker", None).await;

    // Create callback targeting alice
    let callback = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        Some(&alice_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "bob's answer", "callback_id": callback.id });
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &bob_cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "wrong_user");
}

#[tokio::test]
async fn ask_user_callback_untargeted_any_user_can_answer() {
    let (app, pool) = test_app().await;
    let bob_cookie = make_test_cookie(&app, "bob").await.unwrap();

    let agent = create_test_agent(&pool, "Open Asker", None).await;

    // Create callback with no target (any user)
    let callback = create_test_callback(&pool, &agent.id, None, 3600).await;

    let body = serde_json::json!({ "payload": "bob answers", "callback_id": callback.id });
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &bob_cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn terminate_agent_fails_targeted_user_callbacks() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();

    let me_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_id = body_json(me_resp).await["id"].as_str().unwrap().to_string();

    let agent = create_test_agent(&pool, "Doomed Asker", None).await;

    // Create a targeted user-facing callback
    let callback = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        Some(&alice_id),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(callback.target_user_id.as_deref(), Some(alice_id.as_str()));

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

    let cb = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cb.status, saturn::db::CallbackStatus::Failed);
}

#[tokio::test]
async fn get_pending_callbacks_returns_untargeted() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = create_test_agent(&pool, "Asker", None).await;

    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("What color?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cbs = body.as_array().unwrap();
    assert_eq!(cbs.len(), 1);
    assert_eq!(cbs[0]["question"], "What color?");
}

#[tokio::test]
async fn get_pending_callbacks_targeted_for_current_user() {
    let (app, pool) = test_app().await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    let bob_cookie = make_test_cookie(&app, "bob").await.unwrap();

    let me_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_id = body_json(me_resp).await["id"].as_str().unwrap().to_string();

    let agent = create_test_agent(&pool, "Asker", None).await;

    // Create callback targeting alice
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        Some(&alice_id),
        Some("Alice only?"),
        Some(&["yes".into(), "no".into()]),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &alice_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cbs = body.as_array().unwrap();
    assert_eq!(cbs.len(), 1);
    assert_eq!(cbs[0]["question"], "Alice only?");
    assert_eq!(cbs[0]["options"], serde_json::json!(["yes", "no"]));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn get_pending_callbacks_includes_question_and_options() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = create_test_agent(&pool, "Asker", None).await;

    let opts: Vec<String> = vec!["PostgreSQL".into(), "SQLite".into(), "MongoDB".into()];
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Which database?"),
        Some(&opts),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cbs = body.as_array().unwrap();
    assert_eq!(cbs[0]["question"], "Which database?");
    assert_eq!(
        cbs[0]["options"],
        serde_json::json!(["PostgreSQL", "SQLite", "MongoDB"])
    );
}

/// A batched ask (scalar `question`/`options` NULL, `sub_questions` set) must
/// reach the visualizer intact over `/callbacks/pending` so the grouped form
/// restores on reload/reconnect — not just round-trip through the DB.
#[tokio::test]
async fn get_pending_callbacks_includes_sub_questions() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = create_test_agent(&pool, "Asker", None).await;

    let subs = vec![
        saturn::db::SubQuestion {
            question: "Which database?".into(),
            options: vec!["PostgreSQL".into(), "SQLite".into()],
        },
        saturn::db::SubQuestion {
            question: "Hosted or self-managed?".into(),
            options: vec![],
        },
    ];
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        None,
        None,
        Some(&subs),
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cbs = body.as_array().unwrap();
    // Scalar fields stay null for a batch; sub_questions carries the set.
    assert!(cbs[0]["question"].is_null());
    assert!(cbs[0]["options"].is_null());
    assert_eq!(
        cbs[0]["sub_questions"],
        serde_json::json!([
            {"question": "Which database?", "options": ["PostgreSQL", "SQLite"]},
            {"question": "Hosted or self-managed?", "options": []},
        ])
    );
}

/// `/callbacks/pending` must surface `purpose` so a visualizer bootstrapping
/// mid-flow can detect credential-collection asks without the live SSE event;
/// locks the wire shape against an accidental `skip_serializing`.
#[tokio::test]
async fn get_pending_callbacks_includes_purpose_for_credential_callbacks() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = create_test_agent(&pool, "Asker", None).await;

    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Paste the Slack bot token"),
        None,
        None,
        Some(saturn::db::CredentialPurpose::Integration.as_str()),
        Some("dummy-integration-id"),
    )
    .await
    .unwrap();
    // Companion plain ask_user: purpose round-trips as null so the
    // visualizer's "ends-with _credential" branch falls through to plain text.
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("What color?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/callbacks/pending")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let cbs = body.as_array().unwrap();
    // Order is created_at ASC; the credential one comes first.
    assert_eq!(cbs.len(), 2);
    assert_eq!(cbs[0]["purpose"], "integration_credential");
    assert_eq!(cbs[0]["question"], "Paste the Slack bot token");
    // Plain ask_user serializes purpose as JSON null (no skip_serializing).
    assert_eq!(cbs[1]["purpose"], serde_json::Value::Null);
    assert!(
        cbs[1].as_object().unwrap().contains_key("purpose"),
        "purpose key must be present (even as null) so visualizers can branch on it"
    );
}

#[tokio::test]
async fn history_rejects_negative_offset() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?offset=-1", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_query_param");
}

#[tokio::test]
async fn history_rejects_zero_or_negative_limit() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?limit=0", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_query_param");
}

#[tokio::test]
async fn history_rejects_oversized_limit() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?limit=5000", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_query_param");
}

/// Seeds N history entries with increasing timestamps; returns their content.
async fn seed_history_with_timestamps(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    n: usize,
) -> Vec<String> {
    let mut messages = Vec::with_capacity(n);
    for i in 0..n {
        let ts = ((i + 1) * 10) as i64;
        let id = format!("hist-{}-{}", agent_id, i);
        let content = format!("entry-{}", i);
        let json = format!(r#"{{"role":"user","content":"{}"}}"#, content);
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, NULL, NULL, ?)",
        )
        .bind(&id)
        .bind(agent_id)
        .bind(&json)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
        messages.push(content);
    }
    messages
}

#[tokio::test]
async fn history_order_desc_returns_most_recent_first() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/agents/{}/history?order=desc&limit=2",
                    agent.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // DESC: most recent (entry-4) first, then entry-3
    assert_eq!(arr[0]["content"], entries[4]);
    assert_eq!(arr[1]["content"], entries[3]);
    // created_at strictly decreasing
    assert!(arr[0]["created_at"].as_i64().unwrap() > arr[1]["created_at"].as_i64().unwrap());
}

#[tokio::test]
async fn history_order_desc_with_offset_returns_next_older_batch() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/agents/{}/history?order=desc&limit=2&offset=2",
                    agent.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // Skipped entry-4, entry-3; got entry-2, entry-1
    assert_eq!(arr[0]["content"], entries[2]);
    assert_eq!(arr[1]["content"], entries[1]);
}

#[tokio::test]
async fn history_order_desc_returns_all_entries() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/agents/{}/history?order=desc&limit=10",
                    agent.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 5);
    for (i, item) in arr.iter().enumerate() {
        assert_eq!(item["content"], entries[4 - i]);
    }
}

#[tokio::test]
async fn history_order_invalid_returns_400() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?order=invalid", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Body here is axum's default Query rejection (plain text), not our
    // usual {error, code} JSON shape — kept simple via the HistoryOrder enum.
}

#[tokio::test]
async fn history_returns_404_for_missing_agent() {
    let (app, _pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/agents/00000000-0000-0000-0000-000000000000/history")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn history_order_uppercase_returns_400() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?order=ASC", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // serde rejects uppercase since the enum uses #[serde(rename_all = "lowercase")]
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Regression: two byte-identical messages in the same epoch second both come back from REST with distinct ascending `seq` — identity is insertion order, not content or timestamp.
#[tokio::test]
async fn history_identical_entries_same_second_get_distinct_ascending_seq() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let msg = genai::chat::ChatMessage::user("same text");
    let first = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("system"))
        .await
        .unwrap();
    let second = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("system"))
        .await
        .unwrap();
    assert!(second.seq > first.seq, "rowids ascend per insertion");

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2, "both identical-content rows are returned");
    assert_eq!(
        arr[0]["content"], arr[1]["content"],
        "rows are byte-identical apart from seq"
    );
    assert!(arr[0]["content"].to_string().contains("same text"));
    assert_eq!(arr[0]["seq"].as_i64().unwrap(), first.seq);
    assert_eq!(arr[1]["seq"].as_i64().unwrap(), second.seq);
}

/// Ordering follows rowid (insertion order), not second-precision `created_at`: same-timestamp rows return in insertion order under `asc`, reversed under `desc`, each carrying `seq`.
#[tokio::test]
async fn history_order_follows_insertion_order_with_tied_timestamps() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    // Three rows with an identical created_at; rowid is the only tiebreak.
    for i in 0..3 {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, NULL, NULL, 1000)",
        )
        .bind(format!("tied-{}", i))
        .bind(&agent.id)
        .bind(format!(r#"{{"role":"user","content":"entry-{}"}}"#, i))
        .execute(&pool)
        .await
        .unwrap();
    }

    for (order, expected) in [
        ("asc", ["entry-0", "entry-1", "entry-2"]),
        ("desc", ["entry-2", "entry-1", "entry-0"]),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/agents/{}/history?order={}",
                        agent.id, order
                    ))
                    .header("Cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let arr = body.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        for (item, want) in arr.iter().zip(expected) {
            assert_eq!(item["content"], want, "order={}", order);
        }
        let seqs: Vec<Option<i64>> = arr.iter().map(|e| e["seq"].as_i64()).collect();
        assert!(
            seqs.iter().all(|s| s.is_some()),
            "seq present on every entry (order={})",
            order
        );
        let mut sorted = seqs.clone();
        sorted.sort();
        if order == "desc" {
            sorted.reverse();
        }
        assert_eq!(seqs, sorted, "seq follows the requested order ({})", order);
    }
}

#[tokio::test]
async fn history_order_empty_returns_400() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?order=", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Empty string isn't a valid HistoryOrder variant; serde rejects.
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn history_default_order_is_asc() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/history?limit=10", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 5);
    // Default ASC: oldest first
    for (i, item) in arr.iter().enumerate() {
        assert_eq!(item["content"], entries[i]);
    }
}

#[tokio::test]
async fn outbox_rejects_negative_offset() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/agents/{}/outbox?offset=-5", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_query_param");
}

/// Regression: `seq` is never reused even after the table-max row is deleted (compaction deletes-then-reinserts). Without AUTOINCREMENT, SQLite hands the freed rowid to the next insert, colliding with a seq already served to deduping clients.
#[tokio::test]
async fn history_seq_never_reused_after_deleting_the_max_row() {
    let (_app, pool) = test_app().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let msg = genai::chat::ChatMessage::user("m");
    let first = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();
    let second = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();

    // Delete the table-max row, then insert again.
    sqlx::query("DELETE FROM agent_history WHERE rowid = ?")
        .bind(second.seq)
        .execute(&pool)
        .await
        .unwrap();
    let third = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();

    assert!(third.seq > second.seq, "freed max seq must not be reissued");
    assert!(first.seq < second.seq);
}

/// The rename notice's SSE entry carries the persisted row's `seq`/`created_at`, same rule as the executor and settings-notice emit paths.
#[tokio::test]
async fn rename_notice_sse_carries_persisted_row_identity() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = make_test_cookie(&app, "renamer").await.unwrap();
    let agent = create_test_agent(&pool, "Before", None).await;

    let body = serde_json::json!({"title": "After"});
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let (row_seq, row_created_at): (i64, i64) =
        sqlx::query_as("SELECT rowid, created_at FROM agent_history WHERE agent_id = ?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let mut saw_history = false;
    while let Ok(event) = rx.try_recv() {
        if let saturn::events::SystemEvent::AgentHistoryUpdated { agent_id, entry } = event {
            if agent_id == agent.id {
                assert_eq!(
                    entry.get("seq").and_then(|s| s.as_i64()),
                    Some(row_seq),
                    "SSE seq must be the persisted rowid"
                );
                assert_eq!(
                    entry.get("created_at").and_then(|c| c.as_i64()),
                    Some(row_created_at),
                    "SSE created_at must equal the persisted row's timestamp"
                );
                assert_eq!(entry.get("from").and_then(|f| f.as_str()), Some("system"));
                saw_history = true;
            }
        }
    }
    assert!(saw_history, "rename must emit agent.history_updated");
}

/// When persisting the rename notice fails, no `agent.history_updated` is emitted (a backing-less SSE entry would carry a seq no REST fetch returns, desyncing deduping clients); the rename itself still succeeds.
#[tokio::test]
async fn rename_notice_append_failure_suppresses_sse_but_rename_succeeds() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = make_test_cookie(&app, "renamer").await.unwrap();
    let agent = create_test_agent(&pool, "Before", None).await;

    // Break the notice append (and only it): the update path itself never
    // touches agent_history.
    sqlx::query("ALTER TABLE agent_history RENAME TO agent_history_broken")
        .execute(&pool)
        .await
        .unwrap();

    let body = serde_json::json!({"title": "After"});
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}", agent.id))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let updated = body_json(resp).await;
    assert_eq!(updated["title"], "After");

    while let Ok(event) = rx.try_recv() {
        if let saturn::events::SystemEvent::AgentHistoryUpdated { agent_id, .. } = event {
            assert_ne!(
                agent_id, agent.id,
                "no history_updated may be emitted when the row was never persisted"
            );
        }
    }
}

#[tokio::test]
async fn health_answers_without_auth() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"ok");
}
