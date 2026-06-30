use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::config::Config;
use tower::ServiceExt;

// =============================================================================
// Agents
// =============================================================================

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

    // Terminate a2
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

// =============================================================================
// Messages — Inbox
// =============================================================================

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
    // Locks the wire-shape contract: clients read `sender = {kind, id}`,
    // not the dropped `from_agent` column. A future serde rename or
    // projection bug would break the visualizer silently otherwise.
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

// =============================================================================
// Messages — Priority
// =============================================================================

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
    assert_eq!(body["msg_type"], "priority");
    assert_eq!(body["payload"], "urgent!");
}

/// Priority messages must bypass workstream filtering — a workstreamed agent
/// must be discovered by `list_ready_agents` when a Priority message lands
/// even though the message doesn't carry the agent's workstream tag.
///
/// Regression target: the SQL literal `'priority'` in `list_ready_agents`'s
/// IN-clause (`src/db/ops.rs:375`). If that string drifts (left as
/// `'user_priority'` post-rename, or any future typo), the workstreamed
/// agent silently never wakes up on Priority traffic. The `post_priority`
/// happy-path test above only asserts the response shape; it doesn't
/// exercise the dispatch-discovery query.
#[tokio::test]
async fn priority_message_bypasses_workstream_filter_in_list_ready_agents() {
    let pool = crate::common::test_pool().await;

    // Workstreamed idle agent. `create_agent` hardcodes workstream=NULL;
    // use the dedicated `set_agent_workstream` op to set the tag.
    let agent = create_test_agent(&pool, "WorkstreamedAgent", None).await;
    saturn::db::set_agent_workstream(&pool, &agent.id, Some("alpha"))
        .await
        .unwrap();

    // Sanity: a Standard message with no matching workstream tag should NOT
    // make the agent ready (locks the bypass logic from the other direction).
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &agent.id,
        saturn::db::MessageType::Standard,
        None, // workstream tag missing → does NOT match 'alpha'
        "standard out-of-stream",
        None,
        None,
    )
    .await
    .unwrap();
    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert!(
        !ready.iter().any(|a| a.id == agent.id),
        "Standard out-of-workstream message must NOT make a workstreamed agent ready"
    );

    // Now drop in a Priority message with no workstream — the bypass IN-clause
    // is the ONLY path that lets this agent qualify.
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &agent.id,
        saturn::db::MessageType::Priority,
        None,
        "priority out-of-stream",
        None,
        None,
    )
    .await
    .unwrap();
    let ready = saturn::db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|a| a.id == agent.id),
        "Priority message must bypass workstream filter — `list_ready_agents` IN-clause must include 'priority' literal"
    );
}

// =============================================================================
// Messages — Outbox
// =============================================================================

#[tokio::test]
async fn get_outbox() {
    let (app, pool, cookie) = test_app_authed().await;
    let sender = create_test_agent(&pool, "Sender", None).await;
    let receiver = create_test_agent(&pool, "Receiver", None).await;

    // Create messages from sender to receiver
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(sender.id.clone()),
        &receiver.id,
        saturn::db::MessageType::Standard,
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

// =============================================================================
// Messages — Delete
// =============================================================================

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

    // Try to delete via agent_b's URL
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

// =============================================================================
// Callbacks
// =============================================================================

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

    // Create a callback: requester waits, responder must fulfill
    create_test_callback(&pool, &requester.id, Some(&responder.id), 120).await;

    // Check responder's obligations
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

/// `GET /agents/{id}/callbacks` returns the same `Callback` shape as
/// `/callbacks/pending`. Both surfaces should carry `purpose` so the visualizer
/// can branch identically whether it bootstraps via the per-agent obligations
/// endpoint or the per-user pending endpoint. Locks the parallel REST surface
/// against a future custom serializer or projection struct silently dropping
/// the field on this endpoint only.
#[tokio::test]
async fn get_callbacks_endpoint_carries_purpose_for_credential_callbacks() {
    let (app, pool, cookie) = test_app_authed().await;
    let requester = create_test_agent(&pool, "Requester", None).await;

    // User-facing credential callback (to_agent = None, purpose set). The
    // requester sees this in its `awaiting` array — the visualizer reads
    // that to render mid-flight asks the user logged in to fulfill.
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

    // Locks the typed-asker wire shape: clients must read `asker = {kind, id}`,
    // not the legacy `from_agent`/`from_user_id` siblings. A future serde
    // rename or projection bug would break the visualizer silently otherwise.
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

// =============================================================================
// Workstreams
// =============================================================================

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

// =============================================================================
// Graph
// =============================================================================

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

    // Create messages between them to form edges
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::Agent(a1.id.clone()),
        &a2.id,
        saturn::db::MessageType::Standard,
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

// =============================================================================
// Files (serving)
// =============================================================================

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

    // Should be 403 (path resolved outside upload dir) or 404
    assert!(
        resp.status() == StatusCode::FORBIDDEN || resp.status() == StatusCode::NOT_FOUND,
        "expected 403 or 404, got {}",
        resp.status()
    );

    // Cleanup
    let _ = std::fs::remove_file(outside_file);
}

// =============================================================================
// Ask User (callback response via API)
// =============================================================================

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

    // Verify callback is fulfilled
    let cb = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cb.status, saturn::db::CallbackStatus::Fulfilled);
}

/// User responses to `ask_user` callbacks with a stored question must be
/// framed with the original question (and options) so the agent doesn't have
/// to rely on prior-turn tool_call history (which compaction can erase) to
/// disambiguate which of N outstanding asks was just answered.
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

/// A batched `ask_user` (2+ questions on ONE callback) is answered all at once:
/// the user's single JSON payload `[{question,answer}, …]` is framed into ONE
/// CallbackResponse message pairing every question to its answer, with
/// per-question options preserved.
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

    // Try to respond via agent B's inbox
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

    // Try to use the API to respond — should fail because it's not user-facing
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

// =============================================================================
// Agent Creation & Update
// =============================================================================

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

// =============================================================================
// Auth (Phase 0.2)
// =============================================================================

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
    assert!(set_cookie.contains("saturn_session="));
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
                    "saturn_session=definitely-not-a-valid-signed-cookie",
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
    assert!(set_cookie.contains("saturn_session="));
    // Removal cookie is empty-valued or has Max-Age=0 / past expiry.
    assert!(
        set_cookie.contains("Max-Age=0")
            || set_cookie.contains("expires=")
            || set_cookie.contains("saturn_session=;"),
        "expected removal semantics in set-cookie: {}",
        set_cookie
    );
}

#[tokio::test]
async fn list_users_returns_all_users() {
    let (app, _pool) = test_app().await;
    // Log in three users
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
    // Log in once more to get a cookie we can use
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

// =============================================================================
// ask_user targeting (Phase 1)
// =============================================================================

#[tokio::test]
async fn ask_user_callback_targeted_user_can_answer() {
    let (app, pool) = test_app().await;
    let alice_cookie = make_test_cookie(&app, "alice").await.unwrap();
    // Get alice's user ID from /me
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

    // Get alice's user ID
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

    // Bob tries to answer → 403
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

    // Bob answers even though he wasn't specifically targeted → 201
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

    // Get alice's user ID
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

    // Terminate the agent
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

    // Verify the targeted callback was failed
    let cb = saturn::db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cb.status, saturn::db::CallbackStatus::Failed);
}

// =============================================================================
// GET /callbacks/pending
// =============================================================================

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

    // Alice sees it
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

    // Bob does NOT see it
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

/// `/callbacks/pending` must surface the callback's `purpose` so a visualizer
/// bootstrapping mid-flow knows whether an ask is credential-collection
/// (masked input + lock affordance) without needing the live SSE event. The
/// `Callback` shape's serde derive already includes `purpose`; this test
/// locks the wire surface against accidental `skip_serializing` or struct
/// changes.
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
    // Companion plain ask_user — should round-trip as `purpose: null` so the
    // visualizer's "ends-with `_credential`" branch falls through to plain
    // text input.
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

// =============================================================================
// Pagination validation
// =============================================================================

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

// =============================================================================
// History order param
// =============================================================================

/// Seed N history entries for an agent with monotonically increasing timestamps
/// (10, 20, 30, ...). Returns the entries' message strings in insertion order.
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
    // Note: the body shape here is axum's default Query rejection (plain text),
    // not our usual {error, code} JSON shape. The trade-off was accepted to
    // keep the handler simple via the HistoryOrder enum.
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
