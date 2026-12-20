//! Tests for `POST /agents/{id}/inbox/clear`.
//!
//! Bulk-clear runs the per-message cascade from `DELETE /agents/{id}/inbox/{msg_id}`
//! over every unprocessed message: fails linked callbacks, notifies the asker, and
//! fires `auto_terminate_after_callback` for ephemeral forks. Locked here so a
//! refactor of `apply_inbox_message_cascade` can't silently weaken the bulk path.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use tokio::sync::broadcast;
use tower::ServiceExt;

fn post_clear(agent_id: &str, cookie: &str) -> Request<Body> {
    crate::common::req(
        Method::POST,
        &format!("/api/v1/agents/{}/inbox/clear", agent_id),
        cookie,
    )
}

#[tokio::test]
async fn clear_empty_inbox_returns_zero() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "empty", None).await;
    let resp = app.oneshot(post_clear(&agent.id, &cookie)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["deleted"], 0);
    assert_eq!(body["callbacks_failed"], 0);
    assert_eq!(body["auto_terminated_forks"], 0);
}

#[tokio::test]
async fn clear_deletes_all_unprocessed() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "noisy", None).await;
    for i in 0..5 {
        crate::common::create_test_message(&pool, &agent.id, &format!("msg-{}", i)).await;
    }
    let resp = app.oneshot(post_clear(&agent.id, &cookie)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["deleted"], 5);

    let leftover = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(leftover.is_empty(), "inbox must be drained");
}

#[tokio::test]
async fn clear_skips_already_processed_messages() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "mixed", None).await;
    crate::common::create_test_message(&pool, &agent.id, "u-1").await;
    crate::common::create_test_message(&pool, &agent.id, "u-2").await;
    let processed = crate::common::create_test_message(&pool, &agent.id, "p-1").await;
    sqlx::query("UPDATE messages SET processed = 1 WHERE id = ?")
        .bind(&processed.id)
        .execute(&pool)
        .await
        .unwrap();

    let resp = app.oneshot(post_clear(&agent.id, &cookie)).await.unwrap();
    let body = crate::common::body_json(resp).await;
    assert_eq!(
        body["deleted"], 2,
        "only the two unprocessed should be deleted"
    );

    let all = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, processed.id);
}

#[tokio::test]
async fn clear_cascades_callback_failed_for_callback_requests() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("hi"),
            ..db::NewCallback::new(
                &MessageSender::Agent(asker.id.clone()),
                Some(&responder.id),
                60,
            )
        },
    )
    .await
    .unwrap();
    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(&MessageSender::Agent(asker.id.clone()), &responder.id, "hi")
        },
    )
    .await
    .unwrap();

    let resp = app
        .oneshot(post_clear(&responder.id, &cookie))
        .await
        .unwrap();
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["deleted"], 1);
    assert_eq!(body["callbacks_failed"], 1);

    let reread = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(reread.status, db::CallbackStatus::Failed);

    let asker_inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    assert!(asker_inbox
        .iter()
        .any(|m| m.msg_type == MessageType::CallbackFailed
            && m.callback_id.as_deref() == Some(&cb.id)));
}

#[tokio::test]
async fn clear_cascades_user_callback_failed_sse_for_user_asker() {
    // test_app_authed hides its events_tx; test_app_with_events exposes it.
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = {
        // Mirrors test_app_authed's login flow.
        use axum::body::Body;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("Content-Type", "application/json")
                    .uri("/api/v1/login")
                    .body(Body::from(r#"{"display_name":"clearer"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    };
    // Explicit genuine-human fixture; preserve the ordinary login identity.
    let cookie = format!("{cookie}; {}", crate::common::mint_operator_cookie());

    let user = sqlx::query_scalar::<_, String>("SELECT id FROM users WHERE display_name = ?")
        .bind("clearer")
        .fetch_one(&pool)
        .await
        .unwrap();

    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("hi"),
            ..db::NewCallback::new(&MessageSender::User(user.clone()), Some(&responder.id), 60)
        },
    )
    .await
    .unwrap();
    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(&MessageSender::User(user.clone()), &responder.id, "hi")
        },
    )
    .await
    .unwrap();

    let mut rx = events_tx.subscribe();
    let resp = app
        .oneshot(post_clear(&responder.id, &cookie))
        .await
        .unwrap();
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["callbacks_failed"], 1);

    // Drain SSE for UserCallbackFailed; reason is snake_case (wire format).
    let mut got_user_callback_failed = false;
    while let Ok(ev) = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await
    {
        if let Ok(SystemEvent::UserCallbackFailed {
            user_id,
            callback_id,
            reason,
        }) = ev
        {
            if user_id == user && callback_id == cb.id {
                assert_eq!(
                    reason, "message_deleted",
                    "UserCallbackFailed reason must be snake_case `message_deleted`"
                );
                got_user_callback_failed = true;
                break;
            }
        }
    }
    assert!(
        got_user_callback_failed,
        "UserCallbackFailed SSE must fire for user-asker callback"
    );
}

#[tokio::test]
async fn clear_cascades_auto_terminate_for_ephemeral_fork() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;

    // DB primitive pins spawn_callback_id; fork inherits parent's identity.
    let fork = db::create_ephemeral_agent(
        &pool,
        &parent.title,
        parent.role.as_deref(),
        parent.parent_id.as_deref(),
        parent.system_prompt.as_deref(),
        parent.model.as_deref(),
        None,
        parent.workstream.as_deref(),
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();

    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("answer"),
            ..db::NewCallback::new(&MessageSender::Agent(asker.id.clone()), Some(&fork.id), 60)
        },
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();
    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(&MessageSender::Agent(asker.id.clone()), &fork.id, "answer")
        },
    )
    .await
    .unwrap();

    let resp = app.oneshot(post_clear(&fork.id, &cookie)).await.unwrap();
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["deleted"], 1);
    assert_eq!(body["callbacks_failed"], 1);
    assert_eq!(body["auto_terminated_forks"], 1);

    let fork_after = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(fork_after.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn clear_returns_404_for_nonexistent_agent() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(post_clear("does-not-exist", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn clear_is_idempotent() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "twice", None).await;
    crate::common::create_test_message(&pool, &agent.id, "one").await;
    crate::common::create_test_message(&pool, &agent.id, "two").await;

    let first = app
        .clone()
        .oneshot(post_clear(&agent.id, &cookie))
        .await
        .unwrap();
    let first_body = crate::common::body_json(first).await;
    assert_eq!(first_body["deleted"], 2);

    let second = app.oneshot(post_clear(&agent.id, &cookie)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second_body = crate::common::body_json(second).await;
    assert_eq!(second_body["deleted"], 0);
    assert_eq!(second_body["callbacks_failed"], 0);
    assert_eq!(second_body["auto_terminated_forks"], 0);

    // Keeps the unused `broadcast` import used across this file's tests.
    let _ = broadcast::channel::<()>(1);
}
