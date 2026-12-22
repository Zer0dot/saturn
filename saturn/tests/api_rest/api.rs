use crate::common::*;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::config::Config;
use saturn::db::{self, MessageSender, NewCallback, NewMessage};
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn mark_terminated(pool: &sqlx::SqlitePool, agent_id: &str) {
    let (idle, terminated) = (db::AgentStatus::Idle, db::AgentStatus::Terminated);
    db::transition_agent_status(pool, agent_id, idle, terminated)
        .await
        .unwrap();
}

async fn user_id(user: &Api) -> String {
    let me = user.get("/api/v1/me").await.ok();
    me["id"].as_str().unwrap().to_string()
}

async fn answer(user: &Api, agent_id: &str, callback_id: &str, payload: &str) -> Reply {
    let uri = format!("/api/v1/agents/{agent_id}/inbox");
    let body = json!({ "payload": payload, "callback_id": callback_id });
    user.post(&uri, body).await
}

/// Raw GET for byte-exact bodies (`Reply::text` is lossy UTF-8).
async fn download(api: &Api, uri: &str) -> (StatusCode, HeaderMap, Bytes) {
    let response = api.app.clone().oneshot(get_req(uri, &api.cookie)).await;
    let response = response.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes)
}

#[track_caller]
fn assert_private_attachment(headers: &HeaderMap) {
    assert_eq!(headers["cache-control"], "private, max-age=86400");
    assert_eq!(headers["content-disposition"], "attachment");
    assert_eq!(headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn list_get_and_terminate_agents() {
    let (api, pool) = Api::authed().await;
    assert_eq!(api.get("/api/v1/agents").await.ok(), json!([]));
    let agent = create_test_agent(&pool, "Test Agent", Some("researcher")).await;
    let gone = create_test_agent(&pool, "Agent B", None).await;
    mark_terminated(&pool, &gone.id).await;

    let idle = api.get("/api/v1/agents?status=idle").await.ok();
    assert_eq!(idle.as_array().unwrap().len(), 1);
    assert_eq!(idle[0]["id"], agent.id);
    let body = api.get(&format!("/api/v1/agents/{}", agent.id)).await.ok();
    assert_eq!(body["id"], agent.id);
    assert_eq!(body["title"], "Test Agent");
    assert_eq!(body["role"], "researcher");
    assert_eq!(body["status"], "idle");

    let uri = format!("/api/v1/agents/{}/terminate", agent.id);
    let body = api.call(Method::POST, &uri, None).await.ok();
    assert_eq!(body["terminated"], true);
}

#[tokio::test]
async fn agent_routes_reject_missing_terminated_and_invalid_targets() {
    let (api, pool) = Api::authed().await;
    let agent_a = create_test_agent(&pool, "Agent A", None).await;
    let agent_b = create_test_agent(&pool, "Agent B", None).await;
    let dead = create_test_agent(&pool, "Dead Agent", None).await;
    mark_terminated(&pool, &dead.id).await;
    let owned_by_a = create_test_message(&pool, &agent_a.id, "belongs to A").await;
    let processed = create_test_message(&pool, &agent_a.id, "already done").await;
    db::mark_message_processed(&pool, &processed.id)
        .await
        .unwrap();
    let (a, b, dead) = (&agent_a.id, &agent_b.id, &dead.id);
    let payload = || Some(json!({"payload": "test"}));

    for (method, uri, body, status, code) in [
        (
            Method::GET,
            "/api/v1/agents?status=bogus".to_string(),
            None,
            StatusCode::BAD_REQUEST,
            Some("invalid_status"),
        ),
        (
            Method::GET,
            "/api/v1/agents/nonexistent-id".to_string(),
            None,
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::POST,
            "/api/v1/agents/nonexistent-id/terminate".to_string(),
            None,
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/agents/{dead}/terminate"),
            None,
            StatusCode::CONFLICT,
            Some("already_terminated"),
        ),
        (
            Method::GET,
            "/api/v1/agents/nonexistent/inbox".to_string(),
            None,
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::POST,
            "/api/v1/agents/nonexistent/inbox".to_string(),
            payload(),
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/agents/{dead}/inbox"),
            payload(),
            StatusCode::CONFLICT,
            Some("agent_terminated"),
        ),
        (
            Method::PUT,
            format!("/api/v1/agents/{dead}"),
            Some(json!({"title": "Nope"})),
            StatusCode::CONFLICT,
            Some("agent_terminated"),
        ),
        (
            Method::DELETE,
            format!("/api/v1/agents/{b}/inbox/{}", owned_by_a.id),
            None,
            StatusCode::FORBIDDEN,
            Some("wrong_agent"),
        ),
        (
            Method::DELETE,
            format!("/api/v1/agents/{a}/inbox/{}", processed.id),
            None,
            StatusCode::CONFLICT,
            Some("already_processed"),
        ),
        (
            Method::GET,
            "/api/v1/agents/nonexistent/callbacks".to_string(),
            None,
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::GET,
            format!("/api/v1/agents/{a}/outbox?offset=-5"),
            None,
            StatusCode::BAD_REQUEST,
            Some("invalid_query_param"),
        ),
    ] {
        let reply = api.call(method, &uri, body).await;
        match code {
            Some(code) => {
                reply.code(status, code);
            }
            None => {
                reply.is(status);
            }
        }
    }
}

#[tokio::test]
async fn inbox_outbox_and_delete_round_trip() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Inbox Agent", None).await;
    let inbox = format!("/api/v1/agents/{}/inbox", agent.id);
    assert_eq!(api.get(&inbox).await.ok(), json!([]));
    create_test_message(&pool, &agent.id, "Hello 1").await;
    let doomed = create_test_message(&pool, &agent.id, "Hello 2").await;

    let rows = api.get(&inbox).await.ok();
    let rows = rows.as_array().expect("inbox response is an array");
    assert_eq!(rows.len(), 2);
    // Wire-shape pin: clients read `sender = {kind,id}`; no legacy `from_agent`.
    let row = rows[0].as_object().unwrap();
    assert!(
        row.get("from_agent").is_none(),
        "legacy from_agent field must not appear on the Message wire shape"
    );
    assert!(
        row.contains_key("sender"),
        "wire shape must carry typed sender"
    );
    assert_eq!(row["sender"]["kind"], "system");

    let body = api
        .post(&inbox, json!({"payload": "test message"}))
        .await
        .is(StatusCode::CREATED);
    assert_eq!(body["to_agent"], agent.id);
    assert_eq!(body["payload"], "test message");
    assert_eq!(body["msg_type"], "standard");
    let uri = format!("/api/v1/agents/{}/priority", agent.id);
    let body = api
        .post(&uri, json!({"payload": "urgent!"}))
        .await
        .is(StatusCode::CREATED);
    assert_eq!(body["msg_type"], "standard");
    assert_eq!(body["urgency"], "priority");
    assert_eq!(body["payload"], "urgent!");

    let deleted = api.delete(&format!("{inbox}/{}", doomed.id)).await.ok();
    assert_eq!(deleted["deleted"], true);

    let receiver = create_test_agent(&pool, "Receiver", None).await;
    let sender = MessageSender::Agent(agent.id.clone());
    for payload in ["outbox msg 1", "outbox msg 2"] {
        let message = NewMessage::new(&sender, &receiver.id, payload);
        db::create_message(&pool, message).await.unwrap();
    }
    let outbox = format!("/api/v1/agents/{}/outbox", agent.id);
    assert_eq!(api.get(&outbox).await.ok().as_array().unwrap().len(), 2);
}

/// Pins the urgency clause in `list_ready_agents`: if it drifts,
/// workstreamed agents silently never wake on urgent traffic.
#[tokio::test]
async fn priority_message_bypasses_workstream_filter_in_list_ready_agents() {
    let pool = test_pool().await;
    // `create_agent` hardcodes workstream=NULL; set the tag explicitly.
    let agent = create_test_agent(&pool, "WorkstreamedAgent", None).await;
    db::set_agent_workstream(&pool, &agent.id, Some("alpha"))
        .await
        .unwrap();
    let is_ready = || async {
        let ready = db::list_ready_agents(&pool).await.unwrap();
        ready.iter().any(|r| r.agent.id == agent.id)
    };

    // No workstream tag → does not match 'alpha'.
    let standard = NewMessage::new(&MessageSender::System, &agent.id, "standard out-of-stream");
    db::create_message(&pool, standard).await.unwrap();
    assert!(
        !is_ready().await,
        "Standard out-of-workstream message must NOT make a workstreamed agent ready"
    );

    let urgent = NewMessage {
        urgency: db::Urgency::Priority,
        ..NewMessage::new(&MessageSender::System, &agent.id, "priority out-of-stream")
    };
    db::create_message(&pool, urgent).await.unwrap();
    assert!(
        is_ready().await,
        "urgent message must bypass workstream filter — `list_ready_agents` must test m.urgency"
    );
}

/// Pins the class-bypass mirror with `get_next_message`: a callback_request
/// carries the sender's workstream, so an out-of-stream one must still make
/// a workstreamed recipient ready — else asks sit undispatched forever.
#[tokio::test]
async fn out_of_stream_callback_request_makes_workstreamed_agent_ready() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "WorkstreamedAskee", None).await;
    db::set_agent_workstream(&pool, &agent.id, Some("alpha"))
        .await
        .unwrap();
    let request = NewMessage {
        msg_type: db::MessageType::CallbackRequest,
        workstream: Some("beta"), // sender's workstream ≠ recipient's
        ..NewMessage::new(&MessageSender::System, &agent.id, "please answer")
    };
    db::create_message(&pool, request).await.unwrap();

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|r| r.agent.id == agent.id),
        "out-of-stream callback_request must make a workstreamed agent ready"
    );
}

/// Pins the flags + ordering `select_dispatch_batch` relies on: user-sent
/// priority sets `user_priority` and sorts first; agent priority sets no
/// `user_priority` but still sorts ahead of normal (SQL urgent pre-sort);
/// the sender check must read m.sender_kind, not the msg class.
#[tokio::test]
async fn list_ready_agents_flags_user_priority_and_orders_it_first() {
    let pool = test_pool().await;
    let normal = create_test_agent(&pool, "NormalReady", None).await;
    let agent_urgent = create_test_agent(&pool, "AgentUrgent", None).await;
    let user_urgent = create_test_agent(&pool, "UserUrgent", None).await;
    let user_normal = create_test_agent(&pool, "UserNormal", None).await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    let agent = MessageSender::Agent(normal.id.clone());
    let user = MessageSender::User(user.id.clone());
    let (plain, urgent) = (db::Urgency::Normal, db::Urgency::Priority);

    for (from, to, urgency, payload) in [
        (&MessageSender::System, &normal, plain, "plain work"),
        (&agent, &agent_urgent, urgent, "agent urgent"),
        (&user, &user_urgent, urgent, "user urgent"),
        (&user, &user_normal, plain, "user normal"),
    ] {
        let message = NewMessage {
            urgency,
            ..NewMessage::new(from, &to.id, payload)
        };
        db::create_message(&pool, message).await.unwrap();
    }

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert_eq!(ready.len(), 4);
    // Prefix order pins the SQL urgent pre-sort: user-priority first, then the
    // machine-urgent agent, ahead of the normal-tier agents.
    assert_eq!(ready[0].agent.id, user_urgent.id);
    assert_eq!(ready[1].agent.id, agent_urgent.id);
    let flags: std::collections::HashMap<&str, bool> = ready
        .iter()
        .map(|r| (r.agent.id.as_str(), r.user_priority))
        .collect();
    assert!(flags[user_urgent.id.as_str()]);
    assert!(
        !flags[agent_urgent.id.as_str()],
        "agent priority must not set user_priority — sender check must read sender_kind"
    );
    assert!(!flags[normal.id.as_str()]);
    assert!(
        !flags[user_normal.id.as_str()],
        "user NORMAL must not set user_priority — sender check must pair with urgency"
    );
}

/// Per-agent callbacks split obligations from awaiting and carry `purpose`,
/// same shape as `/callbacks/pending`.
#[tokio::test]
async fn agent_callbacks_split_obligations_and_carry_purpose() {
    let (api, pool) = Api::authed().await;
    let requester = create_test_agent(&pool, "Requester", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;
    let callbacks = |id: &str| format!("/api/v1/agents/{id}/callbacks");
    let body = api.get(&callbacks(&responder.id)).await.ok();
    assert_eq!(body["obligations"], json!([]));
    assert_eq!(body["awaiting"], json!([]));

    // Requester waits; responder must fulfill.
    create_test_callback(&pool, &requester.id, Some(&responder.id), 120).await;
    let body = api.get(&callbacks(&responder.id)).await.ok();
    assert_eq!(body["obligations"].as_array().unwrap().len(), 1);
    assert_eq!(body["awaiting"], json!([]));

    // User-facing credential callback (to_agent=None, purpose set) → awaiting.
    let asker = create_test_agent(&pool, "Credential asker", None).await;
    let from = MessageSender::Agent(asker.id.clone());
    let credential = NewCallback {
        question: Some("Paste the credential"),
        purpose: Some(db::CredentialPurpose::Integration.as_str()),
        purpose_ref: Some("int-id-here"),
        ..NewCallback::new(&from, None, 3600)
    };
    db::create_callback(&pool, credential).await.unwrap();
    let body = api.get(&callbacks(&asker.id)).await.ok();
    let awaiting = body["awaiting"].as_array().unwrap();
    assert_eq!(
        awaiting.len(),
        1,
        "credential callback should appear in awaiting"
    );
    let callback = awaiting[0].as_object().unwrap();
    assert_eq!(callback["purpose"], "integration_credential");
    assert!(
        callback.contains_key("purpose"),
        "purpose key must always be present on the Callback wire shape"
    );
    // Wire-shape pin: `asker = {kind,id}` only; no legacy from_agent/from_user_id.
    assert_eq!(callback["asker"]["kind"], "agent");
    assert_eq!(callback["asker"]["id"], asker.id);
    assert!(
        callback.get("from_agent").is_none(),
        "legacy from_agent field must not appear on the Callback wire shape"
    );
    assert!(
        callback.get("from_user_id").is_none(),
        "legacy from_user_id field must not appear on the Callback wire shape"
    );
}

#[tokio::test]
async fn workstreams_list_and_members() {
    let (api, pool) = Api::authed().await;
    assert_eq!(api.get("/api/v1/workstreams").await.ok(), json!([]));
    let backend = create_test_agent(&pool, "Backend Dev", None).await;
    let frontend = create_test_agent(&pool, "Frontend Dev", None).await;
    for (agent, workstream) in [(&backend, "backend"), (&frontend, "frontend")] {
        db::set_agent_workstream(&pool, &agent.id, Some(workstream))
            .await
            .unwrap();
    }

    let ws = api.get("/api/v1/workstreams").await.ok();
    let ws = ws.as_array().unwrap();
    assert_eq!(ws.len(), 2);
    let entry = ws.iter().find(|w| w["id"] == "backend").unwrap();
    assert_eq!(entry["agent_count"], 1);
    let agents = api.get("/api/v1/workstreams/frontend/agents").await.ok();
    let agents = agents.as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["id"], frontend.id);
}

#[tokio::test]
async fn graph_nodes_and_edges() {
    let (api, pool) = Api::authed().await;
    let empty = api.get("/api/v1/graph").await.ok();
    assert_eq!(empty["nodes"], json!([]));
    assert_eq!(empty["edges"], json!([]));
    let a1 = create_test_agent(&pool, "Node A", None).await;
    let a2 = create_test_agent(&pool, "Node B", None).await;
    for (from, to) in [(&a1, &a2), (&a2, &a1)] {
        let from = MessageSender::Agent(from.id.clone());
        let message = NewMessage::new(&from, &to.id, "hello");
        db::create_message(&pool, message).await.unwrap();
    }

    let slim = api.get("/api/v1/graph?nodes_only=true").await.ok();
    assert_eq!(slim["edges"], json!([]));
    let body = api.get("/api/v1/graph").await.ok();
    let edges = body["edges"].as_array().unwrap();
    assert_eq!(body["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(slim["nodes"], body["nodes"]);
    assert_eq!(edges.len(), 2); // A->B and B->A
    for edge in edges {
        assert!(edge["unprocessed_count"].is_number());
        assert_eq!(edge["pending_callback_count"], 0);
    }
}

/// Edge liveness counters: unprocessed inbox messages keep an edge visible
/// past the visualizer's fade TTL; an open agent-to-agent obligation counts
/// on the asker→responder edge; user-facing (ask_user) callbacks live
/// outside the agent graph and count on no edge.
#[tokio::test]
async fn graph_edges_count_unprocessed_and_pending_agent_callbacks() {
    let (api, pool) = Api::authed().await;
    let sender = create_test_agent(&pool, "Sender", None).await;
    let receiver = create_test_agent(&pool, "Receiver", None).await;
    let asker = create_test_agent(&pool, "Asker", None).await;
    let responder = create_test_agent(&pool, "Responder", None).await;
    let user_asker = create_test_agent(&pool, "UserAsker", None).await;
    let other = create_test_agent(&pool, "Other", None).await;
    let from = |agent: &db::Agent| MessageSender::Agent(agent.id.clone());
    let (from_sender, from_asker) = (from(&sender), from(&asker));
    let from_user_asker = from(&user_asker);

    for _ in 0..3 {
        let work = NewMessage::new(&from_sender, &receiver.id, "work to do");
        db::create_message(&pool, work).await.unwrap();
    }
    // The graph's edges are keyed off messages, so send one to seed the edge.
    let request = NewMessage {
        msg_type: db::MessageType::CallbackRequest,
        ..NewMessage::new(&from_asker, &responder.id, "please do the thing")
    };
    db::create_message(&pool, request).await.unwrap();
    create_test_callback(&pool, &asker.id, Some(&responder.id), 60).await;
    let hi = NewMessage::new(&from_user_asker, &other.id, "hi");
    db::create_message(&pool, hi).await.unwrap();
    ask_callback(&pool, &from_user_asker, None, 60, "?").await;

    let body = api.get("/api/v1/graph").await.ok();
    let edges = body["edges"].as_array().unwrap();
    let edge = |a: &db::Agent, b: &db::Agent| {
        edges
            .iter()
            .find(|e| e["from"] == a.id && e["to"] == b.id)
            .unwrap_or_else(|| panic!("expected {}->{} edge", a.title, b.title))
    };
    let work = edge(&sender, &receiver);
    assert_eq!(work["message_count"], 3);
    assert_eq!(work["unprocessed_count"], 3);
    assert_eq!(work["pending_callback_count"], 0);
    assert_eq!(edge(&asker, &responder)["pending_callback_count"], 1);
    for e in edges {
        if e["from"] != asker.id {
            assert_eq!(
                e["pending_callback_count"], 0,
                "user-facing callback must not surface on agent-agent edges"
            );
        }
    }
}

/// Graph nodes carry the per-agent model (`null` = default tier, read by the
/// composer's image warning) and the avatar path.
#[tokio::test]
async fn graph_nodes_carry_model_override_and_avatar_path() {
    let (api, pool) = Api::authed().await;
    let pinned = db::NewAgent {
        model: Some("deepseek::deepseek-v4-flash"),
        ..db::NewAgent::new("Pinned")
    };
    let pinned = db::create_agent(&pool, pinned).await.unwrap();
    let bare = create_test_agent(&pool, "Inherits", None).await;
    let avatar = json!({
        "avatar_path": "data/uploads/abc123.png",
        "avatar_source_path": "data/uploads/def456.jpg",
        "avatar_transform": {"x": 0.0, "y": 0.0, "zoom": 1.0},
    });
    let uri = format!("/api/v1/agents/{}", pinned.id);
    api.put(&uri, avatar).await.ok();

    let body = api.get("/api/v1/graph").await.ok();
    let nodes = body["nodes"].as_array().unwrap();
    let node = |id: &str| nodes.iter().find(|n| n["id"] == id).unwrap();
    assert_eq!(node(&pinned.id)["model"], "deepseek::deepseek-v4-flash");
    assert_eq!(node(&pinned.id)["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(node(&bare.id)["model"], Value::Null);
    assert_eq!(node(&bare.id)["title"], "Inherits");
    assert!(node(&bare.id)["avatar_path"].is_null());
}

#[tokio::test]
async fn arbitrary_upload_types_remain_downloadable_without_private_path_access() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.uploads.dir = dir.path().join("uploads").to_string_lossy().into_owned();
    std::fs::create_dir_all(&config.uploads.dir).unwrap();
    let (app, _pool) = test_app_with_config(config).await;
    let api = Api::login(&app, "file_tester").await;
    for (name, data, mime) in [
        ("score.mid", b"MThd\0\0\xffMTrk".as_slice(), "audio/mid"),
        (
            "mystery.zzzx",
            b"unknown\0\xffbytes".as_slice(),
            "application/octet-stream",
        ),
    ] {
        let boundary = "saturn-file-boundary";
        let mut payload = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        ).into_bytes();
        payload.extend_from_slice(data);
        payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/files")
            .header("cookie", &api.cookie)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(payload))
            .unwrap();
        let reply = api.send(request).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{name}");
        assert_eq!(reply.body["mime_type"], mime, "{name}");
        let filename = std::path::Path::new(reply.body["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let uri = format!("/api/v1/files/{filename}");
        Api::anon(&app).get(&uri).await.is(StatusCode::UNAUTHORIZED);
        let (status, headers, bytes) = download(&api, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], mime);
        assert_private_attachment(&headers);
        assert_eq!(&bytes[..], data);
    }
    let traversal = api.get("/api/v1/files/../saturn.db").await;
    assert_ne!(traversal.status, StatusCode::OK);
}

#[tokio::test]
async fn serve_file_from_uploads_dir_only() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("test.png"), b"fake png data").unwrap();
    // A file outside the upload dir proves `..` cannot reach it.
    let outside_file = dir.path().parent().unwrap().join("secret.txt");
    std::fs::write(&outside_file, b"secret").unwrap();
    let mut config = Config::default();
    config.uploads.dir = dir.path().to_string_lossy().to_string();
    let (app, _pool) = test_app_with_config(config).await;
    let api = Api::login(&app, "test_user").await;

    let unauthenticated = Api::anon(&app).get("/api/v1/files/test.png").await;
    unauthenticated.is(StatusCode::UNAUTHORIZED);
    let (status, headers, bytes) = download(&api, "/api/v1/files/test.png").await;
    assert_eq!(status, StatusCode::OK);
    let content_type = headers["content-type"].to_str().unwrap();
    assert!(
        content_type.contains("image/png"),
        "expected image/png, got {content_type}"
    );
    assert_private_attachment(&headers);
    assert_eq!(&bytes[..], b"fake png data");

    let missing = api.get("/api/v1/files/nonexistent.png").await;
    missing.is(StatusCode::NOT_FOUND);
    let status = api.get("/api/v1/files/../secret.txt").await.status;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "expected 403 or 404, got {status}"
    );
    let _ = std::fs::remove_file(outside_file);
}

/// A user's answer reaches the asker as one `callback_response`: unframed
/// when the callback has no question; framed with the original
/// question/options otherwise (compaction can erase the tool_call history);
/// a batched ask is answered at once, pairing every question to its answer.
#[tokio::test]
async fn ask_user_answers_are_delivered_and_framed() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Asker", None).await;
    let asker = MessageSender::Agent(agent.id.clone());

    // `to_agent=None` is user-facing; no target user means anyone may answer.
    let plain = create_test_callback(&pool, &agent.id, None, 3600).await;
    let msg = answer(&api, &agent.id, &plain.id, "Option A")
        .await
        .is(StatusCode::CREATED);
    assert_eq!(msg["msg_type"], "callback_response");
    assert_eq!(msg["payload"], "Option A");
    assert_eq!(msg["callback_id"], plain.id);
    let plain = callback_row(&pool, &plain.id).await;
    assert_eq!(plain.status, db::CallbackStatus::Fulfilled);

    let options = ["postgres".to_string(), "sqlite".to_string()];
    let framed = NewCallback {
        question: Some("Which database?"),
        options: Some(&options),
        ..NewCallback::new(&asker, None, 3600)
    };
    let framed = db::create_callback(&pool, framed).await.unwrap();
    let msg = answer(&api, &agent.id, &framed.id, "postgres")
        .await
        .is(StatusCode::CREATED);
    let payload = msg["payload"].as_str().unwrap();
    for (part, what) in [
        ("Question:\n\nWhich database?", "the original question"),
        ("Options: postgres, sqlite", "the original options"),
        ("Answer: postgres", "the user's answer"),
    ] {
        assert!(
            payload.contains(part),
            "stored payload must include {what}, got: {payload}"
        );
    }

    let subs = vec![
        db::SubQuestion {
            question: "Which database?".to_string(),
            options: vec!["postgres".to_string(), "sqlite".to_string()],
        },
        db::SubQuestion {
            question: "Deploy now?".to_string(),
            options: vec![],
        },
    ];
    // Batched: scalar question/options are NULL; sub_questions carries the set.
    let batched = NewCallback {
        sub_questions: Some(&subs),
        ..NewCallback::new(&asker, None, 3600)
    };
    let batched = db::create_callback(&pool, batched).await.unwrap();
    let reread = callback_row(&pool, &batched.id).await;
    assert_eq!(reread.sub_questions.as_ref().map(|s| s.len()), Some(2));
    assert_eq!(reread.kind, db::CallbackKind::Ask);
    let answers = json!([
        { "question": "Which database?", "answer": "postgres" },
        { "question": "Deploy now?", "answer": "Yes, ship it" },
    ]);
    let msg = answer(&api, &agent.id, &batched.id, &answers.to_string())
        .await
        .is(StatusCode::CREATED);
    assert_eq!(msg["msg_type"], "callback_response");
    let payload = msg["payload"].as_str().unwrap();
    assert!(
        payload.contains("Question:\n\nWhich database?") && payload.contains("Answer: postgres"),
        "combined response must pair Q1 to its answer, got: {payload}"
    );
    assert!(
        payload.contains("Options: postgres, sqlite"),
        "per-question options must survive into the combined response, got: {payload}"
    );
    assert!(
        payload.contains("Question:\n\nDeploy now?") && payload.contains("Answer: Yes, ship it"),
        "combined response must pair Q2 to its answer, got: {payload}"
    );
    let batched = callback_row(&pool, &batched.id).await;
    assert_eq!(batched.status, db::CallbackStatus::Fulfilled);
}

/// Answers are refused for a resolved callback, the wrong agent, an
/// agent-to-agent callback, or a user other than the targeted one, who can
/// still answer it.
#[tokio::test]
async fn ask_user_answer_admission() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let bob = Api::login(&app, "bob").await;
    let alice_id = user_id(&alice).await;
    let agent_a = create_test_agent(&pool, "Agent A", None).await;
    let agent_b = create_test_agent(&pool, "Agent B", None).await;
    let (a, b) = (&agent_a.id, &agent_b.id);
    let fulfilled = create_test_callback(&pool, a, None, 3600).await;
    db::fulfill_callback(&pool, &fulfilled.id).await.unwrap();
    let untargeted = create_test_callback(&pool, a, None, 3600).await;
    let agent_to_agent = create_test_callback(&pool, a, Some(b), 120).await;
    let asker = MessageSender::Agent(a.clone());
    let targeted = NewCallback {
        target_user: Some(&alice_id),
        ..NewCallback::new(&asker, None, 3600)
    };
    let targeted = db::create_callback(&pool, targeted).await.unwrap();

    for (case, user, agent, callback, status, code) in [
        (
            "already fulfilled",
            &alice,
            a,
            &fulfilled.id,
            StatusCode::CONFLICT,
            None,
        ),
        (
            "wrong agent",
            &alice,
            b,
            &untargeted.id,
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            "not user-facing",
            &alice,
            a,
            &agent_to_agent.id,
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            "other user",
            &bob,
            a,
            &targeted.id,
            StatusCode::FORBIDDEN,
            Some("wrong_user"),
        ),
        (
            "targeted user",
            &alice,
            a,
            &targeted.id,
            StatusCode::CREATED,
            None,
        ),
    ] {
        let reply = answer(user, agent, callback, "answer").await;
        assert_eq!(reply.status, status, "{case}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{case}");
        }
    }
}

#[tokio::test]
async fn terminate_agent_fails_targeted_user_callbacks() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let alice_id = user_id(&alice).await;
    let agent = create_test_agent(&pool, "Doomed Asker", None).await;
    let asker = MessageSender::Agent(agent.id.clone());
    let callback = NewCallback {
        target_user: Some(&alice_id),
        ..NewCallback::new(&asker, None, 3600)
    };
    let callback = db::create_callback(&pool, callback).await.unwrap();
    assert_eq!(callback.target_user_id.as_deref(), Some(alice_id.as_str()));

    let uri = format!("/api/v1/agents/{}/terminate", agent.id);
    alice.call(Method::POST, &uri, None).await.ok();
    let callback = callback_row(&pool, &callback.id).await;
    assert_eq!(callback.status, db::CallbackStatus::Failed);
}

/// `/callbacks/pending` lists the user-facing asks this user may answer
/// (untargeted plus targeted at them) in creation order, with question,
/// options, batched `sub_questions` and `purpose` intact, so a reloading
/// visualizer restores each form without the live SSE event.
#[tokio::test]
async fn pending_callbacks_carry_each_ask_shape_for_the_current_user() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let bob = Api::login(&app, "bob").await;
    let alice_id = user_id(&alice).await;
    let agent = create_test_agent(&pool, "Asker", None).await;
    let asker = MessageSender::Agent(agent.id.clone());

    let credential = NewCallback {
        question: Some("Paste the Slack bot token"),
        purpose: Some(db::CredentialPurpose::Integration.as_str()),
        purpose_ref: Some("dummy-integration-id"),
        ..NewCallback::new(&asker, None, 3600)
    };
    db::create_callback(&pool, credential).await.unwrap();
    ask_callback(&pool, &asker, None, 3600, "What color?").await;
    let yes_no = ["yes".to_string(), "no".to_string()];
    let targeted = NewCallback {
        target_user: Some(&alice_id),
        question: Some("Alice only?"),
        options: Some(&yes_no),
        ..NewCallback::new(&asker, None, 3600)
    };
    db::create_callback(&pool, targeted).await.unwrap();
    let databases: Vec<String> = vec!["PostgreSQL".into(), "SQLite".into(), "MongoDB".into()];
    let options = NewCallback {
        question: Some("Which database?"),
        options: Some(&databases),
        ..NewCallback::new(&asker, None, 3600)
    };
    db::create_callback(&pool, options).await.unwrap();
    let subs = vec![
        db::SubQuestion {
            question: "Which database?".into(),
            options: vec!["PostgreSQL".into(), "SQLite".into()],
        },
        db::SubQuestion {
            question: "Hosted or self-managed?".into(),
            options: vec![],
        },
    ];
    let batched = NewCallback {
        sub_questions: Some(&subs),
        ..NewCallback::new(&asker, None, 3600)
    };
    db::create_callback(&pool, batched).await.unwrap();

    let cbs = alice.get("/api/v1/callbacks/pending").await.ok();
    let cbs = cbs.as_array().unwrap();
    assert_eq!(cbs.len(), 5);
    let find = |question: &str| {
        cbs.iter()
            .position(|cb| cb["question"] == question)
            .unwrap_or_else(|| panic!("no pending ask {question:?}: {cbs:?}"))
    };
    let (credential, plain) = (find("Paste the Slack bot token"), find("What color?"));
    // Order is created_at ASC; the credential one comes first.
    assert!(
        credential < plain,
        "credential ask must list first: {cbs:?}"
    );
    assert_eq!(cbs[credential]["purpose"], "integration_credential");
    // Plain ask_user serializes purpose as JSON null (no skip_serializing).
    assert_eq!(cbs[plain]["purpose"], Value::Null);
    assert!(
        cbs[plain].as_object().unwrap().contains_key("purpose"),
        "purpose key must be present (even as null) so visualizers can branch on it"
    );
    assert_eq!(cbs[find("Alice only?")]["options"], json!(["yes", "no"]));
    assert_eq!(
        cbs[find("Which database?")]["options"],
        json!(["PostgreSQL", "SQLite", "MongoDB"])
    );
    let batch = cbs.iter().find(|cb| !cb["sub_questions"].is_null());
    let batch = batch.expect("batched ask missing");
    // Scalar fields stay null for a batch; sub_questions carries the set.
    assert!(batch["question"].is_null());
    assert!(batch["options"].is_null());
    assert_eq!(
        batch["sub_questions"],
        json!([
            {"question": "Which database?", "options": ["PostgreSQL", "SQLite"]},
            {"question": "Hosted or self-managed?", "options": []},
        ])
    );

    let theirs = bob.get("/api/v1/callbacks/pending").await.ok();
    let theirs = theirs.as_array().unwrap();
    assert_eq!(theirs.len(), 4);
    assert!(theirs.iter().all(|cb| cb["question"] != "Alice only?"));
}

#[tokio::test]
async fn create_and_update_agent() {
    let (api, _pool) = Api::authed().await;
    let body = json!({ "title": "API Agent", "system_prompt": "Be nice" });
    let body = api
        .post("/api/v1/agents", body)
        .await
        .is(StatusCode::CREATED);
    assert_eq!(body["title"], "API Agent");
    assert_eq!(body["system_prompt"], "Be nice");
    assert_eq!(body["idle_timeout_secs"], 0);
    assert_eq!(body["status"], "idle");
    assert!(body["parent_id"].is_null());

    let uri = format!("/api/v1/agents/{}", body["id"].as_str().unwrap());
    let body = json!({ "title": "Updated", "system_prompt": "New prompt" });
    let body = api.put(&uri, body).await.ok();
    assert_eq!(body["title"], "Updated");
    assert_eq!(body["system_prompt"], "New prompt");
    assert_eq!(body["status"], "idle");
}

#[tokio::test]
async fn model_switch_history_exposes_embedded_pdf_through_files_endpoint() {
    use base64::Engine as _;
    use genai::chat::{Binary, ChatMessage, ContentPart, MessageContent};

    let uploads = tempfile::tempdir().unwrap();
    let mut config = test_config();
    config.uploads.dir = uploads.path().to_string_lossy().into_owned();
    let (app, pool) = test_app_with_config(config).await;
    let api = Api::login(&app, "model-switch-user").await;
    let agent = create_test_agent(&pool, "Switching", None).await;
    let pdf = include_bytes!("../fixtures/anthropic_attachments/minimal.pdf");
    let legacy = ChatMessage::user(MessageContent::from_parts(vec![ContentPart::Binary(
        Binary::from_base64(
            "application/octet-stream",
            base64::engine::general_purpose::STANDARD.encode(pdf),
            Some("provider-history.bin".to_string()),
        ),
    )]));
    db::append_history_message(&pool, &agent.id, &legacy, None, Some("self"))
        .await
        .unwrap();

    let uri = format!("/api/v1/agents/{}", agent.id);
    api.put(&uri, json!({"model": "claude-opus-4-8"}))
        .await
        .ok();
    let history = api.get(&format!("{uri}/history?order=asc")).await.ok();
    let marker = history[0]["content"][0]["Text"].as_str().unwrap();
    assert_eq!(history[0]["from"], "self:delivered");
    assert!(marker.ends_with(".pdf (application/pdf)]"), "{marker}");
    assert!(history[0].to_string().find("Base64").is_none());
    let filename = marker
        .strip_prefix("[File: ")
        .unwrap()
        .split_once(" (")
        .unwrap()
        .0;

    let (status, headers, bytes) = download(&api, &format!("/api/v1/files/{filename}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/pdf");
    assert_private_attachment(&headers);
    assert_eq!(bytes, &pdf[..]);
}

/// Avatar fields: echoed and persisted through the TEXT column; absent keys
/// leave them alone (absent != null); each updates alone; mixed plain +
/// avatar updates keep the SET bind order; null clears; corrupt stored JSON
/// reads as null, not a 500.
#[tokio::test]
async fn avatar_fields_patch_persist_and_clear() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Pictured", None).await;
    let uri = format!("/api/v1/agents/{}", agent.id);

    let full = json!({
        "avatar_path": "data/uploads/abc123.png",
        "avatar_source_path": "data/uploads/def456.jpg",
        "avatar_transform": {"x": 12.5, "y": 40.0, "zoom": 2.0},
    });
    let body = api.put(&uri, full).await.ok();
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["x"], 12.5);
    assert_eq!(body["avatar_transform"]["y"], 40.0);
    assert_eq!(body["avatar_transform"]["zoom"], 2.0);
    let fetched = api.get(&uri).await.ok();
    assert_eq!(fetched["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(fetched["avatar_transform"]["zoom"], 2.0);

    let body = api.put(&uri, json!({"title": "Renamed"})).await.ok();
    assert_eq!(body["title"], "Renamed");
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["zoom"], 2.0);

    let transform = json!({"avatar_transform": {"x": 9.0, "y": 8.0, "zoom": 3.0}});
    let body = api.put(&uri, transform).await.ok();
    assert_eq!(body["avatar_path"], "data/uploads/abc123.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["zoom"], 3.0);

    let mixed = json!({
        "title": "Partial2",
        "role": "mixer",
        "avatar_path": "data/uploads/new789.png",
    });
    let body = api.put(&uri, mixed).await.ok();
    assert_eq!(body["title"], "Partial2");
    assert_eq!(body["role"], "mixer");
    assert_eq!(body["avatar_path"], "data/uploads/new789.png");
    assert_eq!(body["avatar_source_path"], "data/uploads/def456.jpg");
    assert_eq!(body["avatar_transform"]["x"], 9.0);

    let cleared = json!({
        "avatar_path": null,
        "avatar_source_path": null,
        "avatar_transform": null,
    });
    let body = api.put(&uri, cleared).await.ok();
    assert!(body["avatar_path"].is_null());
    assert!(body["avatar_source_path"].is_null());
    assert!(body["avatar_transform"].is_null());
    let fetched = api.get(&uri).await.ok();
    assert!(fetched["avatar_path"].is_null());
    assert!(fetched["avatar_transform"].is_null());

    let corrupt = "UPDATE agents SET avatar_transform = 'not json{' WHERE id = ?";
    exec(&pool, corrupt, &[&agent.id]).await;
    assert!(api.get(&uri).await.ok()["avatar_transform"].is_null());
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn login_creates_then_returns_the_same_user() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    let reply = anon
        .post("/api/v1/login", json!({"display_name": "alice"}))
        .await;
    let set_cookie = reply.header("set-cookie").to_string();
    let body = reply.ok();
    assert!(set_cookie.contains("__Host-saturn_session="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert_eq!(body["display_name"], "alice");
    assert!(body["id"].is_string());

    let again = anon
        .post("/api/v1/login", json!({"display_name": "alice"}))
        .await
        .ok();
    assert_eq!(again["id"], body["id"]);
}

#[tokio::test]
async fn login_trims_and_validates_display_name() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    let body = anon
        .post("/api/v1/login", json!({"display_name": "   carol   "}))
        .await
        .ok();
    assert_eq!(body["display_name"], "carol");
    for name in ["   ".to_string(), "a".repeat(65)] {
        let reply = anon
            .post("/api/v1/login", json!({ "display_name": name }))
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name:?}");
        assert_eq!(reply.body["code"], "invalid_display_name", "{name:?}");
    }
}

#[tokio::test]
async fn unauthenticated_requests_are_rejected() {
    let (app, _pool) = test_app().await;
    let bogus = "__Host-saturn_session=definitely-not-a-valid-signed-cookie";
    for (case, cookie, uri, code) in [
        ("no cookie", "", "/api/v1/agents", Some("unauthorized")),
        ("bogus cookie", bogus, "/api/v1/agents", None),
        ("no cookie on /me", "", "/api/v1/me", None),
    ] {
        let reply = Api::new(&app, cookie).get(uri).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{case}");
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{case}");
        }
    }
}

#[tokio::test]
async fn me_returns_current_user() {
    let (api, _pool) = Api::authed().await;
    let body = api.get("/api/v1/me").await.ok();
    assert_eq!(body["display_name"], "test_user");
}

#[tokio::test]
async fn list_users_returns_all_users() {
    let (app, _pool) = test_app().await;
    for name in ["alice", "bob", "carol"] {
        let body = json!({ "display_name": name });
        Api::anon(&app).post("/api/v1/login", body).await;
    }
    let alice = Api::login(&app, "alice").await;
    let users = alice.get("/api/v1/users").await.ok();
    let names: Vec<&str> = users
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["display_name"].as_str().unwrap())
        .collect();
    for name in ["alice", "bob", "carol"] {
        assert!(names.contains(&name), "{name}");
    }
}

/// The rename notice's SSE entry carries the persisted row's `seq`/`created_at`, same rule as the executor and settings-notice emit paths.
#[tokio::test]
async fn rename_notice_sse_carries_persisted_row_identity() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let api = Api::login(&app, "renamer").await;
    let agent = create_test_agent(&pool, "Before", None).await;

    let uri = format!("/api/v1/agents/{}", agent.id);
    api.put(&uri, json!({"title": "After"})).await.ok();
    let (row_seq, row_created_at): (i64, i64) =
        sqlx::query_as("SELECT rowid, created_at FROM agent_history WHERE agent_id = ?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();

    let mut saw_history = false;
    for event in drain(&mut rx) {
        if let SystemEvent::AgentHistoryUpdated { agent_id, entry } = event {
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
    let api = Api::login(&app, "renamer").await;
    let agent = create_test_agent(&pool, "Before", None).await;
    // Break the notice append (and only it): the update path itself never
    // touches agent_history.
    exec(
        &pool,
        "ALTER TABLE agent_history RENAME TO agent_history_broken",
        &[],
    )
    .await;

    let uri = format!("/api/v1/agents/{}", agent.id);
    let updated = api.put(&uri, json!({"title": "After"})).await.ok();
    assert_eq!(updated["title"], "After");
    for event in drain(&mut rx) {
        if let SystemEvent::AgentHistoryUpdated { agent_id, .. } = event {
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
    let reply = Api::anon(&app).get("/health").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, "ok");
}
