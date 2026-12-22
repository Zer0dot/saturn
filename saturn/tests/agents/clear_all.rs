//! Behavioral coverage for `POST /agents/clear-all` (canvas-wide drain):
//! Pass 1 fails each agent's outgoing asks + awaiting-user callbacks; Pass 2
//! drains inboxes (Pass 1 byproducts + pre-existing queued work) via
//! `apply_inbox_message_cascade`. Dedup guard: callbacks Pass 1 already
//! failed don't re-emit SSE during the Pass 2 drain. `AgentsInboxesCleared`
//! fires once at the end with aggregate counts; terminated agents skipped.

use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use sqlx::SqlitePool;

use crate::common::{
    ask_callback, callback_row, create_test_agent, create_test_callback, create_test_message,
    drain, exec, test_app, test_app_with_events, Api, Reply,
};

const CLEAR_ALL: &str = "/api/v1/agents/clear-all";

async fn clear_all(api: &Api) -> Reply {
    api.call(Method::POST, CLEAR_ALL, None).await
}

async fn inbox_len(pool: &SqlitePool, agent_id: &str) -> usize {
    db::get_agent_inbox(pool, agent_id, false)
        .await
        .unwrap()
        .len()
}

async fn terminated_agent(pool: &SqlitePool, title: &str) -> db::Agent {
    let agent = create_test_agent(pool, title, None).await;
    db::transition_agent_status(pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    agent
}

#[tokio::test]
async fn clear_all_drains_every_non_terminated_agent_inbox() {
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "a", None).await;
    let b = create_test_agent(&pool, "b", None).await;
    create_test_message(&pool, &a.id, "hello a").await;
    create_test_message(&pool, &b.id, "hello b").await;
    create_test_message(&pool, &b.id, "more for b").await;

    let body = clear_all(&api).await.ok();
    assert_eq!(body["agents_cleared"], 2);
    assert_eq!(body["messages_deleted_total"], 3);
    for agent_id in [&a.id, &b.id] {
        assert_eq!(
            inbox_len(&pool, agent_id).await,
            0,
            "agent {agent_id} inbox must be empty after clear-all"
        );
    }
}

#[tokio::test]
async fn clear_all_skips_terminated_agents() {
    let (api, pool) = Api::authed().await;
    let alive = create_test_agent(&pool, "alive", None).await;
    let dead = terminated_agent(&pool, "ghost").await;
    // Injected directly since terminated agents are excluded from list_agents.
    create_test_message(&pool, &dead.id, "untouched").await;
    create_test_message(&pool, &alive.id, "queued").await;

    let body = clear_all(&api).await.ok();
    assert_eq!(body["agents_cleared"], 1);
    assert_eq!(body["messages_deleted_total"], 1);
    assert_eq!(inbox_len(&pool, &alive.id).await, 0);
    assert_eq!(
        inbox_len(&pool, &dead.id).await,
        1,
        "terminated agent's inbox must NOT be drained"
    );
}

#[tokio::test]
async fn clear_all_fails_outgoing_asks_and_drains_pass1_byproducts() {
    // A asks B, B asks A: Pass 1 writes cascade callback_failed into both
    // inboxes, Pass 2 drains those byproducts — neither inbox has leftovers.
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "a", None).await;
    let b = create_test_agent(&pool, "b", None).await;
    let cb_a_asks_b = create_test_callback(&pool, &a.id, Some(&b.id), 30).await;
    let cb_b_asks_a = create_test_callback(&pool, &b.id, Some(&a.id), 30).await;

    let body = clear_all(&api).await.ok();
    assert_eq!(body["agents_cleared"], 2);
    assert_eq!(
        body["outbound_callbacks_failed"], 2,
        "both A→B and B→A failed"
    );
    for cb_id in [&cb_a_asks_b.id, &cb_b_asks_a.id] {
        assert_eq!(
            callback_row(&pool, cb_id).await.status,
            CallbackStatus::Failed
        );
    }
    for agent_id in [&a.id, &b.id] {
        assert_eq!(
            inbox_len(&pool, agent_id).await,
            0,
            "agent {agent_id} inbox must be empty post-clear"
        );
    }
}

#[tokio::test]
async fn clear_all_fails_awaiting_user_callbacks() {
    let (api, pool) = Api::authed().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    // ask_user callback shape: agent asker, user responder (to_agent = None).
    let asker_sender = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &asker_sender, None, 30, "what's your name?").await;

    let body = clear_all(&api).await.ok();
    assert_eq!(body["awaiting_user_callbacks_failed"], 1);
    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        CallbackStatus::Failed
    );
}

#[tokio::test]
async fn clear_all_dedup_guard_prevents_double_cascade() {
    // Pins the cascade-dedup guard: mimics Pass 1 already having failed the
    // callback + queued a callback_request; Pass 2 must not re-cascade.
    let (api, pool) = Api::authed().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let asker_sender = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(&pool, &asker_sender, Some(&responder.id), 30, "status?").await;
    exec(
        &pool,
        "UPDATE callbacks SET status = 'failed' WHERE id = ?",
        &[&cb.id],
    )
    .await;
    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(&asker_sender, &responder.id, "status?")
        },
    )
    .await
    .unwrap();

    clear_all(&api).await.ok();

    // Without the guard, the cascade would re-fire CallbackFailed and write
    // a duplicate message into the asker's inbox for this pre-failed callback.
    let leftover = inbox_len(&pool, &asker.id).await;
    assert_eq!(
        leftover, 0,
        "dedup guard should prevent re-cascading for an already-failed callback; \
         got {leftover} messages in asker's inbox"
    );
}

#[tokio::test]
async fn clear_all_emits_single_agents_inboxes_cleared_event() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    create_test_agent(&pool, "a", None).await;
    create_test_agent(&pool, "b", None).await;
    let mut rx = events_tx.subscribe();

    clear_all(&api).await.ok();
    // Lets a duplicate emitted from a spawned task reach the queue.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let cleared: Vec<usize> = drain(&mut rx)
        .into_iter()
        .filter_map(|ev| match ev {
            SystemEvent::AgentsInboxesCleared { agents_cleared, .. } => Some(agents_cleared),
            _ => None,
        })
        .collect();
    assert_eq!(
        cleared,
        vec![2],
        "exactly one AgentsInboxesCleared event must fire"
    );
}

#[tokio::test]
async fn clear_all_returns_aggregate_counters() {
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "a", None).await;
    let b = create_test_agent(&pool, "b", None).await;
    create_test_callback(&pool, &a.id, Some(&b.id), 30).await;
    create_test_message(&pool, &a.id, "queued1").await;
    create_test_message(&pool, &b.id, "queued2").await;

    let body = clear_all(&api).await.ok();
    for counter in [
        "agents_cleared",
        "messages_deleted_total",
        "outbound_callbacks_failed",
        "awaiting_user_callbacks_failed",
        "inbound_callbacks_failed",
        "auto_terminated_forks",
    ] {
        assert!(body[counter].is_number(), "{counter}: {body}");
    }
}

#[tokio::test]
async fn clear_all_empty_canvas_returns_zeros() {
    let (api, pool) = Api::authed().await;
    terminated_agent(&pool, "ghost").await;

    let body = clear_all(&api).await.ok();
    assert_eq!(body["agents_cleared"], 0);
    assert_eq!(body["messages_deleted_total"], 0);
}

#[tokio::test]
async fn clear_all_requires_auth() {
    let (app, _pool) = test_app().await;
    clear_all(&Api::anon(&app))
        .await
        .is(StatusCode::UNAUTHORIZED);
}
