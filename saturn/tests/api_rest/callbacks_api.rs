//! Callbacks/asks API redesign: by-id point read, the unified user-scoped
//! `GET /callbacks` collection (role/agent/status filters + pagination), the
//! `kind` discriminant, and `POST /ask` → 202 + `Location`.

use crate::common::get_req;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use saturn::db::{self, CallbackKind, MessageSender};
use tower::ServiceExt;

fn post_ask(agent_id: &str, cookie: &str, question: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/api/v1/agents/{}/ask", agent_id))
        .header("Cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "question": question }).to_string(),
        ))
        .unwrap()
}

/// The headline: user A asks agent X, then fetches their asks to agent X.
/// Locks the 202 + `Location`, the `target_id` fork→parent derivation, and the
/// `role=asked&agent=` filter.
#[tokio::test]
async fn ask_then_list_returns_user_asks_to_agent_with_target_id() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;

    // POST /ask → 202 Accepted + Location at the callback.
    let resp = app
        .clone()
        .oneshot(post_ask(&agent_x.id, &cookie, "what time is it?"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let loc = resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        loc.starts_with("/api/v1/callbacks/"),
        "Location points at the callback: {loc}"
    );

    // GET /callbacks?role=asked&agent=X → the one ask, target_id == X, kind ask.
    let resp = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/callbacks?role=asked&agent={}", agent_x.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let arr = crate::common::body_json(resp).await;
    let arr = arr.as_array().unwrap();
    assert_eq!(arr.len(), 1, "user-a's one ask to agent-x");
    assert_eq!(arr[0]["target_id"], serde_json::json!(agent_x.id));
    assert_eq!(arr[0]["kind"], "ask");

    // The Location dereferences to the same callback.
    assert_eq!(
        app.clone()
            .oneshot(get_req(&loc, &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // A filter for a different agent returns nothing.
    let resp = app
        .clone()
        .oneshot(get_req(
            "/api/v1/callbacks?role=asked&agent=someone-else",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(
        crate::common::body_json(resp)
            .await
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

/// `GET /callbacks/{id}` is the asker's (or targeted answerer's) private read;
/// another user gets 404 (existence not leaked), and a missing id is 404.
#[tokio::test]
async fn get_callback_by_id_is_scoped_to_asker() {
    let (app, pool) = crate::common::test_app().await;
    let cookie_a = crate::common::mint_signed_session_cookie("user-a");
    let cookie_b = crate::common::mint_signed_session_cookie("user-b");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;

    let resp = app
        .clone()
        .oneshot(post_ask(&agent_x.id, &cookie_a, "q"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let loc = resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    assert_eq!(
        app.clone()
            .oneshot(get_req(&loc, &cookie_a))
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "asker sees their own callback"
    );
    assert_eq!(
        app.clone()
            .oneshot(get_req(&loc, &cookie_b))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND,
        "a different user cannot read it (404, not 403)"
    );
    assert_eq!(
        app.clone()
            .oneshot(get_req("/api/v1/callbacks/does-not-exist", &cookie_a))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn list_callbacks_validates_role_status_and_pagination() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");

    // Missing role → 400.
    assert_eq!(
        app.clone()
            .oneshot(get_req("/api/v1/callbacks", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Invalid role → 400.
    assert_eq!(
        app.clone()
            .oneshot(get_req("/api/v1/callbacks?role=bogus", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Valid role, no asks yet → 200 + empty array.
    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/callbacks?role=pending", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        crate::common::body_json(resp)
            .await
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // Invalid pagination → 400.
    assert_eq!(
        app.clone()
            .oneshot(get_req("/api/v1/callbacks?role=asked&limit=0", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Unknown status → 400 (consistent with role, not a silent empty list).
    assert_eq!(
        app.clone()
            .oneshot(get_req(
                "/api/v1/callbacks?role=asked&status=bogus",
                &cookie
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

/// The derived `kind` discriminant classifies each callback shape.
#[tokio::test]
async fn kind_discriminant_classifies_callbacks() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let a = MessageSender::Agent(asker.id.clone());

    let ask = db::create_callback(
        &pool,
        &a,
        Some(&responder.id),
        60,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let spawn = db::create_callback(
        &pool,
        &a,
        Some(&responder.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let cred = db::create_callback(
        &pool,
        &a,
        None,
        60,
        None,
        None,
        None,
        None,
        Some("integration_credential"),
        Some("int-1"),
    )
    .await
    .unwrap();
    let signal = db::create_callback(
        &pool,
        &MessageSender::System,
        Some(&responder.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let kind = |c: db::Callback| c.kind;
    assert_eq!(
        kind(db::get_callback(&pool, &ask.id).await.unwrap().unwrap()),
        CallbackKind::Ask
    );
    assert_eq!(
        kind(db::get_callback(&pool, &spawn.id).await.unwrap().unwrap()),
        CallbackKind::Spawn
    );
    assert_eq!(
        kind(db::get_callback(&pool, &cred.id).await.unwrap().unwrap()),
        CallbackKind::Credential
    );
    assert_eq!(
        kind(db::get_callback(&pool, &signal.id).await.unwrap().unwrap()),
        CallbackKind::Signal
    );
}

/// A batched ask_user callback (sub_questions set, scalar question NULL)
/// round-trips through the DB and classifies as `Ask`.
#[tokio::test]
async fn batched_callback_sub_questions_round_trip_and_classifies_as_ask() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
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
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        None,
        60,
        None,
        None,
        None,
        Some(&subs),
        None,
        None,
    )
    .await
    .unwrap();

    let reread = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread.sub_questions.as_deref(), Some(subs.as_slice()));
    // Scalar question/options stay NULL for a batch.
    assert!(reread.question.is_none());
    assert!(reread.options.is_none());
    assert_eq!(reread.kind, CallbackKind::Ask);
}

/// The legacy `/callbacks/asked` alias still works and now carries `kind`
/// additively; `target_id` stays null there (the unified endpoint derives it).
#[tokio::test]
async fn alias_asked_returns_array_with_kind() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    assert_eq!(
        app.clone()
            .oneshot(post_ask(&agent_x.id, &cookie, "q"))
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );

    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/callbacks/asked", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let arr = crate::common::body_json(resp).await;
    let arr = arr.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["kind"], "ask");
    assert!(
        arr[0]["target_id"].is_null(),
        "legacy alias does not derive target_id"
    );
}

/// POST an ask and return the created callback id (from the response body).
async fn ask(app: &axum::Router, agent_id: &str, cookie: &str, q: &str) -> String {
    let resp = app
        .clone()
        .oneshot(post_ask(agent_id, cookie, q))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    crate::common::body_json(resp).await["callback_id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn count(app: &axum::Router, uri: &str, cookie: &str) -> usize {
    let resp = app.clone().oneshot(get_req(uri, cookie)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    crate::common::body_json(resp)
        .await
        .as_array()
        .unwrap()
        .len()
}

/// `?status=` filters the unified list by lifecycle state.
#[tokio::test]
async fn list_callbacks_status_filter() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    let cb1 = ask(&app, &agent_x.id, &cookie, "q1").await;
    let _cb2 = ask(&app, &agent_x.id, &cookie, "q2").await;
    db::fulfill_callback(&pool, &cb1).await.unwrap();

    assert_eq!(
        count(
            &app,
            "/api/v1/callbacks?role=asked&status=fulfilled",
            &cookie
        )
        .await,
        1
    );
    assert_eq!(
        count(&app, "/api/v1/callbacks?role=asked&status=pending", &cookie).await,
        1
    );
    assert_eq!(
        count(&app, "/api/v1/callbacks?role=asked", &cookie).await,
        2
    );
}

/// `limit`/`offset` actually page (locks the `LIMIT ? OFFSET ?` bind order).
#[tokio::test]
async fn list_callbacks_paginates() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    for i in 0..3 {
        ask(&app, &agent_x.id, &cookie, &format!("q{i}")).await;
    }
    assert_eq!(
        count(&app, "/api/v1/callbacks?role=asked&limit=2", &cookie).await,
        2
    );
    assert_eq!(
        count(
            &app,
            "/api/v1/callbacks?role=asked&limit=2&offset=2",
            &cookie
        )
        .await,
        1
    );
}

/// An agent-asker callback is canvas-shared: any authed user (not just the
/// asker) can read it by id. Complements the user-asker 404 isolation test.
#[tokio::test]
async fn get_callback_by_id_agent_asker_is_canvas_shared() {
    let (app, pool) = crate::common::test_app().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        60,
        None,
        Some("q"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let viewer = crate::common::mint_signed_session_cookie("some-viewer");
    let resp = app
        .clone()
        .oneshot(get_req(&format!("/api/v1/callbacks/{}", cb.id), &viewer))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "agent-asker callbacks are canvas-shared (visible to any authed user)"
    );
}

/// The legacy `/callbacks/asked` surface serializes the new resolution metadata
/// (`resolved_at`/`fail_reason`) now that they're in `CALLBACK_COLUMNS`.
#[tokio::test]
async fn legacy_asked_surfaces_resolution_fields() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie("user-a");
    let agent_x = crate::common::create_test_agent(&pool, "agent-x", None).await;
    let cb = ask(&app, &agent_x.id, &cookie, "q").await;
    db::fail_callback(&pool, &cb, "message_deleted")
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(get_req("/api/v1/callbacks/asked", &cookie))
        .await
        .unwrap();
    let body = crate::common::body_json(resp).await;
    let item = &body.as_array().unwrap()[0];
    assert!(
        item["resolved_at"].is_i64(),
        "resolved_at surfaces on the legacy alias"
    );
    assert_eq!(item["fail_reason"], "message_deleted");
    assert_eq!(item["status"], "failed");
}

/// Regression: the duplicate-batched-answer bug. Two fulfillments of the SAME
/// pending callback used to both pass the status guard and both enqueue a
/// `CallbackResponse` inbox row. `fulfill_callback` is now a compare-and-swap,
/// so exactly one fulfillment wins the claim — only the winner persists the
/// response and creates the inbox message; the loser is told the callback is
/// already resolved and delivers nothing.
#[tokio::test]
async fn fulfill_callback_compare_and_swap_blocks_duplicate_response() {
    let (_app, pool) = crate::common::test_app().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    // user-facing ask_user callback (to_agent = None, agent asker).
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        None,
        60,
        None,
        Some("pick one"),
        Some(&["a".to_string(), "b".to_string()]),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Two fulfillment paths race past the pending guard; each delivers (persist
    // + inbox message) only when it wins the CAS.
    let mut delivered = 0;
    for answer in ["a", "b"] {
        if db::fulfill_callback(&pool, &cb.id).await.unwrap() {
            db::set_callback_response_payload(&pool, &cb.id, answer)
                .await
                .unwrap();
            db::create_message(
                &pool,
                &MessageSender::User("user-a".into()),
                &asker.id,
                db::MessageType::CallbackResponse,
                None,
                answer,
                Some(&cb.id),
                None,
            )
            .await
            .unwrap();
            delivered += 1;
        }
    }
    assert_eq!(delivered, 1, "only the CAS winner delivers a response");

    // Exactly one CallbackResponse landed in the agent's inbox.
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    let responses = inbox
        .iter()
        .filter(|m| m.msg_type == db::MessageType::CallbackResponse)
        .count();
    assert_eq!(
        responses, 1,
        "duplicate fulfillment must not double the inbox"
    );

    let resolved = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(resolved.status, db::CallbackStatus::Fulfilled);
}

/// Regression: if the write that follows a winning CAS claim fails before any
/// response is delivered, `reopen_callback` reverts the claim to `pending` so
/// the response is retryable rather than lost behind `callback_already_resolved`.
/// A second claim must then succeed (single-delivery preserved — the first claim
/// delivered nothing). The guard must only ever undo a `fulfilled` row.
#[tokio::test]
async fn reopen_callback_makes_a_failed_post_claim_write_retryable() {
    let (_app, pool) = crate::common::test_app().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(asker.id.clone()),
        None,
        60,
        None,
        Some("pick one"),
        Some(&["a".to_string(), "b".to_string()]),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // First claim wins, but imagine the follow-up payload write faulted: revert.
    assert!(db::fulfill_callback(&pool, &cb.id).await.unwrap());
    assert!(
        db::reopen_callback(&pool, &cb.id).await.unwrap(),
        "a fulfilled claim reverts to pending"
    );
    assert_eq!(
        db::get_callback(&pool, &cb.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );

    // The retry re-claims cleanly and delivers.
    assert!(
        db::fulfill_callback(&pool, &cb.id).await.unwrap(),
        "reopened callback is claimable again"
    );
    db::set_callback_response_payload(&pool, &cb.id, "a")
        .await
        .unwrap();

    // Guard: reopen never resurrects a row that isn't currently fulfilled.
    db::fail_callback(&pool, &cb.id, "agent terminated")
        .await
        .unwrap();
    assert!(
        !db::reopen_callback(&pool, &cb.id).await.unwrap(),
        "reopen is a no-op on a non-fulfilled (failed) callback"
    );
    assert_eq!(
        db::get_callback(&pool, &cb.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Failed
    );
}
