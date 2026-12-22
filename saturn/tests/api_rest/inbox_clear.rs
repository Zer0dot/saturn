//! `POST /agents/{id}/inbox/clear` runs the per-message cascade of
//! `DELETE /agents/{id}/inbox/{msg_id}` over every unprocessed message: fails
//! linked callbacks, notifies the asker, and auto-terminates ephemeral forks.

use super::support::user_id;
use crate::common::*;
use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus, Callback, MessageSender, MessageType};
use saturn::events::SystemEvent;
use serde_json::Value;

async fn clear(api: &Api, agent_id: &str) -> Value {
    let uri = format!("/api/v1/agents/{agent_id}/inbox/clear");
    api.call(Method::POST, &uri, None).await.ok()
}

/// `deleted`, `callbacks_failed` and `auto_terminated_forks`.
fn counts(body: &Value) -> [&Value; 3] {
    [
        &body["deleted"],
        &body["callbacks_failed"],
        &body["auto_terminated_forks"],
    ]
}

/// A pending callback from `asker` to `to` plus its request in `to`'s inbox.
async fn callback_request(pool: &sqlx::SqlitePool, asker: &MessageSender, to: &str) -> Callback {
    let cb = ask_callback(pool, asker, Some(to), 60, "hi").await;
    let request = db::NewMessage {
        msg_type: MessageType::CallbackRequest,
        callback_id: Some(&cb.id),
        ..db::NewMessage::new(asker, to, "hi")
    };
    db::create_message(pool, request).await.unwrap();
    cb
}

#[tokio::test]
async fn clear_deletes_only_unprocessed_messages_and_is_idempotent() {
    let (api, pool) = Api::authed().await;
    let empty = create_test_agent(&pool, "empty", None).await;
    assert_eq!(counts(&clear(&api, &empty.id).await), [0, 0, 0]);

    let agent = create_test_agent(&pool, "mixed", None).await;
    for i in 0..5 {
        create_test_message(&pool, &agent.id, &format!("msg-{i}")).await;
    }
    let processed = create_test_message(&pool, &agent.id, "p-1").await;
    let sql = "UPDATE messages SET processed = 1 WHERE id = ?";
    exec(&pool, sql, &[&processed.id]).await;

    let first = clear(&api, &agent.id).await;
    assert_eq!(first["deleted"], 5, "only the unprocessed are deleted");
    let unprocessed = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(unprocessed.is_empty(), "inbox must be drained");
    let all = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    let ids: Vec<_> = all.iter().map(|m| &m.id).collect();
    assert_eq!(ids, [&processed.id]);

    let second = clear(&api, &agent.id).await;
    assert_eq!(counts(&second), [0, 0, 0]);
}

#[tokio::test]
async fn clear_cascades_callback_failed_for_callback_requests() {
    let (api, pool) = Api::authed().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let from = MessageSender::Agent(asker.id.clone());
    let cb = callback_request(&pool, &from, &responder.id).await;

    let body = clear(&api, &responder.id).await;
    assert_eq!(body["deleted"], 1);
    assert_eq!(body["callbacks_failed"], 1);
    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        db::CallbackStatus::Failed
    );
    let asker_inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    assert!(asker_inbox
        .iter()
        .any(|m| m.msg_type == MessageType::CallbackFailed
            && m.callback_id.as_deref() == Some(&cb.id)));
}

#[tokio::test]
async fn clear_cascades_user_callback_failed_sse_for_user_asker() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "clearer").await;
    let user = user_id(&pool, "clearer").await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = callback_request(&pool, &MessageSender::User(user.clone()), &responder.id).await;
    let mut rx = events.subscribe();

    let body = clear(&api, &responder.id).await;
    assert_eq!(body["callbacks_failed"], 1);
    let reason = drain(&mut rx).into_iter().find_map(|event| match event {
        SystemEvent::UserCallbackFailed {
            user_id,
            callback_id,
            reason,
        } if user_id == user && callback_id == cb.id => Some(reason),
        _ => None,
    });
    let reason = reason.expect("UserCallbackFailed SSE must fire for a user asker");
    assert_eq!(reason, "message_deleted", "snake_case wire reason");
}

#[tokio::test]
async fn clear_cascades_auto_terminate_for_ephemeral_fork() {
    let (api, pool) = Api::authed().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = fork(&pool, &parent.title, &parent, Some(0)).await;
    let from = MessageSender::Agent(asker.id.clone());
    let cb = callback_request(&pool, &from, &fork.id).await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    let body = clear(&api, &fork.id).await;
    assert_eq!(counts(&body), [1, 1, 1]);
    assert_eq!(
        agent_row(&pool, &fork.id).await.status,
        AgentStatus::Terminated
    );
}

#[tokio::test]
async fn clear_returns_404_for_nonexistent_agent() {
    let (api, _pool) = Api::authed().await;
    let uri = "/api/v1/agents/does-not-exist/inbox/clear";
    let reply = api.call(Method::POST, uri, None).await;
    reply.is(StatusCode::NOT_FOUND);
}
