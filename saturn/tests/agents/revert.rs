//! Tests for `POST /agents/{id}/revert` — rewinding a conversation: delete
//! own history rows `seq >= from_seq`, clear the queued inbox, settle an
//! interrupted turn first, and clear a lingering errored state.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use http_body_util::BodyExt;
use saturn::db::{self, AgentStatus, HistoryOrder};
use saturn::events::SystemEvent;
use serde_json::json;
use tower::ServiceExt;

fn revert_req(agent_id: &str, cookie: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/revert", agent_id))
        .header("cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn append(pool: &sqlx::SqlitePool, agent_id: &str, role: ChatRole, text: &str, from: &str) {
    let msg = ChatMessage {
        role,
        content: MessageContent::from_text(text),
        options: None,
    };
    db::append_history_message(pool, agent_id, &msg, None, Some(from))
        .await
        .unwrap();
}

/// Seed a four-row conversation; returns each row's seq in insertion order.
async fn seed_conversation(pool: &sqlx::SqlitePool, agent_id: &str) -> Vec<i64> {
    append(
        pool,
        agent_id,
        ChatRole::User,
        "first ask",
        "user:u1:tester",
    )
    .await;
    append(pool, agent_id, ChatRole::Assistant, "first answer", "self").await;
    append(
        pool,
        agent_id,
        ChatRole::User,
        "second ask",
        "user:u1:tester",
    )
    .await;
    append(pool, agent_id, ChatRole::Assistant, "second answer", "self").await;
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .iter()
        .map(|e| e.get("seq").and_then(|s| s.as_i64()).unwrap())
        .collect()
}

async fn history_texts(pool: &sqlx::SqlitePool, agent_id: &str) -> String {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn set_status_raw(pool: &sqlx::SqlitePool, id: &str, status: &str) {
    sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
        .bind(status)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn revert_deletes_rows_from_seq_and_emits_event() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    // Bystander with higher seqs pins the delete's agent_id scoping.
    let bystander = crate::common::create_test_agent(&pool, "Bystander", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    seed_conversation(&pool, &bystander.id).await;

    let mut rx = events.subscribe();
    // Cut at the second user ask: it and the answer after it are deleted.
    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": seqs[2] }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["deleted"], 2);

    let blob = history_texts(&pool, &agent.id).await;
    assert!(blob.contains("first ask"), "{blob}");
    assert!(blob.contains("first answer"), "{blob}");
    assert!(!blob.contains("second ask"), "{blob}");
    assert!(!blob.contains("second answer"), "{blob}");

    let bystander_blob = history_texts(&pool, &bystander.id).await;
    assert!(bystander_blob.contains("second answer"), "{bystander_blob}");

    let mut reverted = None;
    let mut stopped = false;
    while let Ok(evt) = rx.try_recv() {
        match evt {
            SystemEvent::HistoryReverted {
                agent_id,
                from_seq,
                deleted,
            } => reverted = Some((agent_id, from_seq, deleted)),
            SystemEvent::AgentStopped { id, .. } if id == agent.id => stopped = true,
            _ => {}
        }
    }
    assert_eq!(reverted, Some((agent.id.clone(), seqs[2], 2)));
    assert!(stopped);
}

#[tokio::test]
async fn revert_clears_inbox_and_errored_state() {
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "test_user")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    crate::common::create_test_message(&pool, &agent.id, "queued after the anchor").await;
    // set_agent_errored only flips from a mid-turn status.
    set_status_raw(&pool, &agent.id, "executing").await;
    db::set_agent_errored(&pool, &agent.id, "provider exploded")
        .await
        .unwrap();

    let mut rx = events.subscribe();
    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": seqs[3] }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["inbox_cleared"], 1);

    let inbox = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(inbox.is_empty());
    let refreshed = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(refreshed.status, AgentStatus::Idle);

    let mut idle_announced = false;
    while let Ok(evt) = rx.try_recv() {
        if let SystemEvent::AgentStatusChanged { id, status } = evt {
            if id == agent.id && status == "idle" {
                idle_announced = true;
            }
        }
    }
    assert!(idle_announced);
}

#[tokio::test]
async fn revert_waits_for_an_interrupted_turn_to_settle() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    set_status_raw(&pool, &agent.id, "executing").await;

    // The interrupted turn writes one more row before settling; skipping the
    // wait would delete only the 4 seeded rows and strand this one.
    let settle_pool = pool.clone();
    let settle_id = agent.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        append(
            &settle_pool,
            &settle_id,
            ChatRole::Assistant,
            "partial turn output",
            "self",
        )
        .await;
        set_status_raw(&settle_pool, &settle_id, "idle").await;
    });

    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": seqs[0] }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["deleted"], 5);
    assert!(!history_texts(&pool, &agent.id)
        .await
        .contains("partial turn output"));
}

#[tokio::test]
async fn revert_times_out_when_the_turn_never_settles() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    set_status_raw(&pool, &agent.id, "executing").await;

    // Real clock: pausing auto-advances sqlx's pool-acquire timers too and
    // 500s flakily under parallel load. Costs the full 10s settle-wait.
    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": seqs[0] }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "revert_timeout");
    // Timeout deletes nothing.
    assert!(history_texts(&pool, &agent.id).await.contains("first ask"));
}

// Pins the in-loop terminate guard: abort with 400, delete nothing — but the
// already-drained inbox stays drained (documented destructive partial effect).
#[tokio::test]
async fn revert_aborts_without_deleting_when_agent_terminates_mid_settle() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    crate::common::create_test_message(&pool, &agent.id, "queued").await;
    set_status_raw(&pool, &agent.id, "executing").await;

    let settle_pool = pool.clone();
    let settle_id = agent.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        set_status_raw(&settle_pool, &settle_id, "terminated").await;
    });

    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": seqs[0] }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "revert_target_terminated");
    assert!(history_texts(&pool, &agent.id).await.contains("first ask"));
    let inbox = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(inbox.is_empty());
}

#[tokio::test]
async fn revert_rejects_bad_seq_forks_and_terminated() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Rewinder", None).await;
    seed_conversation(&pool, &agent.id).await;

    let resp = app
        .clone()
        .oneshot(revert_req(&agent.id, &cookie, json!({ "from_seq": 0 })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "invalid_from_seq");

    let snapshot = db::get_latest_history_rowid(&pool, &agent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        &agent.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &agent.id,
        snapshot,
    )
    .await
    .unwrap();
    let resp = app
        .clone()
        .oneshot(revert_req(&fork.id, &cookie, json!({ "from_seq": 1 })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(resp).await["code"],
        "revert_target_is_ephemeral_fork"
    );

    // Past-the-end anchor is a valid no-op, not an error.
    let resp = app
        .clone()
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({ "from_seq": 999999 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["deleted"], 0);

    let resp = app
        .clone()
        .oneshot(revert_req(
            "no-such-agent",
            &cookie,
            json!({ "from_seq": 1 }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(resp).await["code"], "revert_target_not_found");

    set_status_raw(&pool, &agent.id, "terminated").await;
    let resp = app
        .clone()
        .oneshot(revert_req(&agent.id, &cookie, json!({ "from_seq": 1 })))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "revert_target_terminated");
}

#[tokio::test]
async fn stale_precompaction_seq_is_rejected_without_retargeting_new_rows() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "StaleAnchor", None).await;
    let old_seqs = seed_conversation(&pool, &agent.id).await;
    let stale_seq = old_seqs[2];
    db::replace_history_prefix_with_summary(
        &pool,
        &agent.id,
        &ChatMessage::assistant("compacted prefix"),
        old_seqs[3],
    )
    .await
    .unwrap();
    let before = history_texts(&pool, &agent.id).await;

    let response = app
        .oneshot(revert_req(
            &agent.id,
            &cookie,
            json!({"from_seq": stale_seq}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(response).await["code"], "revert_anchor_changed");
    assert_eq!(history_texts(&pool, &agent.id).await, before);
}
