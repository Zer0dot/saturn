//! Callbacks/asks API: by-id reads, unified `GET /callbacks` (role/agent/
//! status filters + pagination), the `kind` discriminant, `POST /ask` → 202.

use crate::common::{
    ask_callback, callback_row, create_test_agent, test_app, test_pool, Api, Reply,
};
use axum::http::StatusCode;
use saturn::db::{self, CallbackKind, MessageSender};
use serde_json::json;

async fn ask(user: &Api, agent_id: &str, question: &str) -> Reply {
    let uri = format!("/api/v1/agents/{agent_id}/ask");
    user.post(&uri, json!({ "question": question })).await
}

/// User asks agent X then lists asks; locks 202+Location, target_id
/// fork→parent derivation, and the `role=asked&agent=` filter.
#[tokio::test]
async fn ask_then_list_returns_user_asks_to_agent_with_target_id() {
    let (app, pool) = test_app().await;
    let user = Api::login(&app, "user-a").await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;

    let reply = ask(&user, &agent_x.id, "what time is it?").await;
    let loc = reply.header("location").to_string();
    reply.is(StatusCode::ACCEPTED);
    assert!(
        loc.starts_with("/api/v1/callbacks/"),
        "Location points at the callback: {loc}"
    );

    let uri = format!("/api/v1/callbacks?role=asked&agent={}", agent_x.id);
    let asks = user.get(&uri).await.ok();
    assert_eq!(
        asks.as_array().unwrap().len(),
        1,
        "user-a's one ask to agent-x"
    );
    assert_eq!(asks[0]["target_id"], json!(agent_x.id));
    assert_eq!(asks[0]["kind"], "ask");

    user.get(&loc).await.ok();
    let uri = "/api/v1/callbacks?role=asked&agent=someone-else";
    assert_eq!(user.get(uri).await.ok(), json!([]));
}

/// `GET /callbacks/{id}`: a user asker's callback is visible only to that
/// user (404, not 403, so existence is not leaked); an agent asker's is
/// canvas-shared.
#[tokio::test]
async fn get_callback_by_id_scopes_user_askers_and_shares_agent_askers() {
    let (app, pool) = test_app().await;
    let user_a = Api::login(&app, "user-a").await;
    let user_b = Api::login(&app, "user-b").await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    let asker = create_test_agent(&pool, "asker", None).await;

    let reply = ask(&user_a, &agent_x.id, "q").await;
    let user_ask = reply.header("location").to_string();
    reply.is(StatusCode::ACCEPTED);
    let agent_asker = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &agent_asker, Some(&agent_x.id), 60, "q").await;
    let agent_ask = format!("/api/v1/callbacks/{}", cb.id);

    for (viewer, uri, status, why) in [
        (
            &user_a,
            user_ask.as_str(),
            StatusCode::OK,
            "the asker reads it",
        ),
        (
            &user_b,
            user_ask.as_str(),
            StatusCode::NOT_FOUND,
            "another user cannot",
        ),
        (
            &user_a,
            "/api/v1/callbacks/does-not-exist",
            StatusCode::NOT_FOUND,
            "missing id",
        ),
        (
            &user_b,
            agent_ask.as_str(),
            StatusCode::OK,
            "agent askers are canvas-shared",
        ),
    ] {
        assert_eq!(viewer.get(uri).await.status, status, "{why}");
    }
}

/// Unified `GET /callbacks`: role is required and validated, an unknown
/// status is 400 (not a silent empty list), `?status=` filters by lifecycle
/// state and `limit`/`offset` page (locks the `LIMIT ? OFFSET ?` bind order).
#[tokio::test]
async fn list_callbacks_validates_filters_and_paginates() {
    let (app, pool) = test_app().await;
    let user = Api::login(&app, "user-a").await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    let mut asked = Vec::new();
    for question in ["q0", "q1", "q2"] {
        let body = ask(&user, &agent_x.id, question)
            .await
            .is(StatusCode::ACCEPTED);
        asked.push(body["callback_id"].as_str().unwrap().to_string());
    }
    db::fulfill_callback(&pool, &asked[0]).await.unwrap();

    for (query, status, len) in [
        ("", StatusCode::BAD_REQUEST, None),
        ("?role=bogus", StatusCode::BAD_REQUEST, None),
        ("?role=asked&limit=0", StatusCode::BAD_REQUEST, None),
        ("?role=asked&status=bogus", StatusCode::BAD_REQUEST, None),
        ("?role=pending", StatusCode::OK, Some(0)),
        ("?role=asked", StatusCode::OK, Some(3)),
        ("?role=asked&status=fulfilled", StatusCode::OK, Some(1)),
        ("?role=asked&status=pending", StatusCode::OK, Some(2)),
        ("?role=asked&limit=2", StatusCode::OK, Some(2)),
        ("?role=asked&limit=2&offset=2", StatusCode::OK, Some(1)),
        ("?role=asked&limit=1&offset=2", StatusCode::OK, Some(1)),
    ] {
        let body = user
            .get(&format!("/api/v1/callbacks{query}"))
            .await
            .is(status);
        if let Some(len) = len {
            assert_eq!(body.as_array().unwrap().len(), len, "{query}");
        }
    }
}

/// The derived `kind` discriminant classifies each callback shape.
#[tokio::test]
async fn kind_discriminant_classifies_callbacks() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let a = MessageSender::Agent(asker.id.clone());
    let to = Some(responder.id.as_str());
    let ask = db::NewCallback {
        question: Some("q"),
        ..db::NewCallback::new(&a, to, 60)
    };
    let credential = db::NewCallback {
        purpose: Some("integration_credential"),
        purpose_ref: Some("int-1"),
        ..db::NewCallback::new(&a, None, 60)
    };
    for (callback, kind) in [
        (ask, CallbackKind::Ask),
        (db::NewCallback::new(&a, to, 60), CallbackKind::Spawn),
        (credential, CallbackKind::Credential),
        (
            db::NewCallback::new(&MessageSender::System, to, 60),
            CallbackKind::Signal,
        ),
    ] {
        let created = db::create_callback(&pool, callback).await.unwrap();
        assert_eq!(callback_row(&pool, &created.id).await.kind, kind);
    }
}

/// Batched ask_user (sub_questions set, scalar question NULL) round-trips
/// and classifies as `Ask`.
#[tokio::test]
async fn batched_callback_sub_questions_round_trip_and_classifies_as_ask() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let subs = vec![
        db::SubQuestion {
            question: "Color?".to_string(),
            options: vec!["red".to_string(), "blue".to_string()],
        },
        db::SubQuestion {
            question: "Size?".to_string(),
            options: vec![],
        },
    ];
    let asker = MessageSender::Agent(asker.id.clone());
    let cb = db::NewCallback {
        sub_questions: Some(&subs),
        ..db::NewCallback::new(&asker, None, 60)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();

    let reread = callback_row(&pool, &cb.id).await;
    assert_eq!(reread.sub_questions.as_deref(), Some(subs.as_slice()));
    assert!(reread.question.is_none());
    assert!(reread.options.is_none());
    assert_eq!(reread.kind, CallbackKind::Ask);
}

/// The legacy `/callbacks/asked` alias still works and now carries `kind`;
/// `target_id` stays null there (only the unified endpoint derives it).
#[tokio::test]
async fn alias_asked_returns_array_with_kind() {
    let (app, pool) = test_app().await;
    let user = Api::login(&app, "user-a").await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    ask(&user, &agent_x.id, "q").await.is(StatusCode::ACCEPTED);

    let asks = user.get("/api/v1/callbacks/asked").await.ok();
    assert_eq!(asks.as_array().unwrap().len(), 1);
    assert_eq!(asks[0]["kind"], "ask");
    assert!(
        asks[0]["target_id"].is_null(),
        "legacy alias does not derive target_id"
    );
}

/// The legacy `/callbacks/asked` surface serializes resolution metadata
/// (`resolved_at`/`fail_reason`) from `CALLBACK_COLUMNS`.
#[tokio::test]
async fn legacy_asked_surfaces_resolution_fields() {
    let (app, pool) = test_app().await;
    let user = Api::login(&app, "user-a").await;
    let agent_x = create_test_agent(&pool, "agent-x", None).await;
    let cb = ask(&user, &agent_x.id, "q").await.is(StatusCode::ACCEPTED);
    let cb = cb["callback_id"].as_str().unwrap();
    db::fail_callback(&pool, cb, "message_deleted")
        .await
        .unwrap();

    let asks = user.get("/api/v1/callbacks/asked").await.ok();
    assert!(
        asks[0]["resolved_at"].is_i64(),
        "resolved_at surfaces on the legacy alias"
    );
    assert_eq!(asks[0]["fail_reason"], "message_deleted");
    assert_eq!(asks[0]["status"], "failed");
}

/// Regression: two fulfillments of one pending callback both passed the
/// status guard and enqueued duplicate inbox rows; the CAS admits one winner.
#[tokio::test]
async fn fulfill_callback_compare_and_swap_blocks_duplicate_response() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let options = ["a".to_string(), "b".to_string()];
    let agent = MessageSender::Agent(asker.id.clone());
    let cb = db::NewCallback {
        question: Some("pick one"),
        options: Some(&options),
        ..db::NewCallback::new(&agent, None, 60)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();

    let user = MessageSender::User("user-a".into());
    let mut delivered = 0;
    for answer in ["a", "b"] {
        if db::fulfill_callback(&pool, &cb.id).await.unwrap() {
            db::set_callback_response_payload(&pool, &cb.id, answer)
                .await
                .unwrap();
            let response = db::NewMessage {
                msg_type: db::MessageType::CallbackResponse,
                callback_id: Some(&cb.id),
                ..db::NewMessage::new(&user, &asker.id, answer)
            };
            db::create_message(&pool, response).await.unwrap();
            delivered += 1;
        }
    }
    assert_eq!(delivered, 1, "only the CAS winner delivers a response");

    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    let responses = inbox
        .iter()
        .filter(|m| m.msg_type == db::MessageType::CallbackResponse)
        .count();
    assert_eq!(
        responses, 1,
        "duplicate fulfillment must not double the inbox"
    );
    let resolved = callback_row(&pool, &cb.id).await;
    assert_eq!(resolved.status, db::CallbackStatus::Fulfilled);
}

/// Regression: if the post-claim write fails before delivery, `reopen_callback`
/// reverts the claim to `pending` (retryable, not stuck behind
/// `callback_already_resolved`); only undoes a `fulfilled` row.
#[tokio::test]
async fn reopen_callback_makes_a_failed_post_claim_write_retryable() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let asker = MessageSender::Agent(asker.id.clone());
    let options = ["a".to_string(), "b".to_string()];
    let cb = db::NewCallback {
        question: Some("pick one"),
        options: Some(&options),
        ..db::NewCallback::new(&asker, None, 60)
    };
    let cb = db::create_callback(&pool, cb).await.unwrap();

    assert!(db::fulfill_callback(&pool, &cb.id).await.unwrap());
    assert!(
        db::reopen_callback(&pool, &cb.id).await.unwrap(),
        "a fulfilled claim reverts to pending"
    );
    let reopened = callback_row(&pool, &cb.id).await;
    assert_eq!(reopened.status, db::CallbackStatus::Pending);

    assert!(
        db::fulfill_callback(&pool, &cb.id).await.unwrap(),
        "reopened callback is claimable again"
    );
    db::set_callback_response_payload(&pool, &cb.id, "a")
        .await
        .unwrap();
    assert!(!db::fail_callback(&pool, &cb.id, "agent terminated")
        .await
        .unwrap());
    let answered = callback_row(&pool, &cb.id).await;
    assert_eq!(answered.status, db::CallbackStatus::Fulfilled);
    assert_eq!(answered.response_payload.as_deref(), Some("a"));
    assert!(answered.fail_reason.is_none());

    let pending = ask_callback(&pool, &asker, None, 60, "another question").await;
    assert_eq!(pending.status, db::CallbackStatus::Pending);
    assert!(pending.response_payload.is_none());
    assert!(!db::reopen_callback(&pool, &pending.id).await.unwrap());
    let unchanged = callback_row(&pool, &pending.id).await;
    assert_eq!(unchanged.status, db::CallbackStatus::Pending);
    assert!(unchanged.response_payload.is_none());

    assert!(db::fail_callback(&pool, &pending.id, "agent terminated")
        .await
        .unwrap());
    let failed = callback_row(&pool, &pending.id).await;
    assert_eq!(failed.status, db::CallbackStatus::Failed);
    assert!(failed.response_payload.is_none());
    assert_eq!(failed.fail_reason.as_deref(), Some("agent terminated"));

    assert!(!db::reopen_callback(&pool, &pending.id).await.unwrap());
    let unchanged = callback_row(&pool, &pending.id).await;
    assert_eq!(unchanged.status, db::CallbackStatus::Failed);
    assert!(unchanged.response_payload.is_none());
    assert_eq!(unchanged.fail_reason, failed.fail_reason);

    assert!(!db::fulfill_callback(&pool, &pending.id).await.unwrap());
    let unchanged = callback_row(&pool, &pending.id).await;
    assert_eq!(unchanged.status, db::CallbackStatus::Failed);
    assert!(unchanged.response_payload.is_none());
    assert_eq!(unchanged.fail_reason, failed.fail_reason);
}
