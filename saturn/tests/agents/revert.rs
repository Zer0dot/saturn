//! Tests for `POST /agents/{id}/revert` — rewinding a conversation: delete
//! own history rows `seq >= from_seq`, clear the queued inbox, settle an
//! interrupted turn first, and clear a lingering errored state.

use axum::http::StatusCode;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use saturn::db::{self, AgentStatus, HistoryOrder};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, fork, test_app_with_events,
    Api, Reply,
};

async fn revert(api: &Api, agent_id: &str, from_seq: i64) -> Reply {
    let uri = format!("/api/v1/agents/{agent_id}/revert");
    api.post(&uri, json!({ "from_seq": from_seq })).await
}

async fn append(pool: &SqlitePool, agent_id: &str, role: ChatRole, text: &str, from: &str) {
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
async fn seed_conversation(pool: &SqlitePool, agent_id: &str) -> Vec<i64> {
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

async fn history_texts(pool: &SqlitePool, agent_id: &str) -> String {
    db::get_history_entries(pool, agent_id, 1000, 0, HistoryOrder::Asc)
        .await
        .unwrap()
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn set_status_raw(pool: &SqlitePool, id: &str, status: &str) {
    exec(
        pool,
        "UPDATE agents SET status = ? WHERE id = ?",
        &[status, id],
    )
    .await;
}

/// An authed app with a seeded "Rewinder" agent; returns its row seqs.
async fn rewinder() -> (Api, SqlitePool, db::Agent, Vec<i64>) {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    (api, pool, agent, seqs)
}

#[tokio::test]
async fn revert_deletes_rows_from_seq_and_emits_event() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "Rewinder", None).await;
    // Bystander with higher seqs pins the delete's agent_id scoping.
    let bystander = create_test_agent(&pool, "Bystander", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    seed_conversation(&pool, &bystander.id).await;
    let mut rx = events.subscribe();

    // Cut at the second user ask: it and the answer after it are deleted.
    assert_eq!(revert(&api, &agent.id, seqs[2]).await.ok()["deleted"], 2);

    let blob = history_texts(&pool, &agent.id).await;
    assert!(blob.contains("first ask"), "{blob}");
    assert!(blob.contains("first answer"), "{blob}");
    assert!(!blob.contains("second ask"), "{blob}");
    assert!(!blob.contains("second answer"), "{blob}");
    let bystander_blob = history_texts(&pool, &bystander.id).await;
    assert!(bystander_blob.contains("second answer"), "{bystander_blob}");

    let events = drain(&mut rx);
    let reverted = events.iter().rev().find_map(|evt| match evt {
        SystemEvent::HistoryReverted {
            agent_id,
            from_seq,
            deleted,
        } => Some((agent_id.clone(), *from_seq, *deleted)),
        _ => None,
    });
    assert_eq!(reverted, Some((agent.id.clone(), seqs[2], 2)));
    assert!(events
        .iter()
        .any(|evt| matches!(evt, SystemEvent::AgentStopped { id, .. } if *id == agent.id)));
}

#[tokio::test]
async fn revert_clears_inbox_and_errored_state() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "Rewinder", None).await;
    let seqs = seed_conversation(&pool, &agent.id).await;
    create_test_message(&pool, &agent.id, "queued after the anchor").await;
    // set_agent_errored only flips from a mid-turn status.
    set_status_raw(&pool, &agent.id, "executing").await;
    db::set_agent_errored(&pool, &agent.id, "provider exploded")
        .await
        .unwrap();
    let mut rx = events.subscribe();

    let body = revert(&api, &agent.id, seqs[3]).await.ok();
    assert_eq!(body["inbox_cleared"], 1);
    let inbox = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(inbox.is_empty());
    assert_eq!(agent_row(&pool, &agent.id).await.status, AgentStatus::Idle);
    assert!(drain(&mut rx).iter().any(|evt| matches!(evt,
        SystemEvent::AgentStatusChanged { id, status } if *id == agent.id && status == "idle")));
}

#[tokio::test]
async fn revert_waits_for_an_interrupted_turn_to_settle() {
    let (api, pool, agent, seqs) = rewinder().await;
    set_status_raw(&pool, &agent.id, "executing").await;

    // The interrupted turn writes one more row before settling; skipping the
    // wait would delete only the 4 seeded rows and strand this one.
    let (settle_pool, settle_id) = (pool.clone(), agent.id.clone());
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

    assert_eq!(revert(&api, &agent.id, seqs[0]).await.ok()["deleted"], 5);
    assert!(!history_texts(&pool, &agent.id)
        .await
        .contains("partial turn output"));
}

#[tokio::test]
async fn revert_times_out_when_the_turn_never_settles() {
    let (api, pool, agent, seqs) = rewinder().await;
    set_status_raw(&pool, &agent.id, "executing").await;

    // Real clock: pausing auto-advances sqlx's pool-acquire timers too and
    // 500s flakily under parallel load. Costs the full 10s settle-wait.
    revert(&api, &agent.id, seqs[0])
        .await
        .code(StatusCode::CONFLICT, "revert_timeout");
    assert!(
        history_texts(&pool, &agent.id).await.contains("first ask"),
        "timeout deletes nothing"
    );
}

/// The in-loop terminate guard aborts with 400 and deletes nothing, but the
/// already-drained inbox stays drained (a documented destructive effect).
#[tokio::test]
async fn revert_aborts_without_deleting_when_agent_terminates_mid_settle() {
    let (api, pool, agent, seqs) = rewinder().await;
    create_test_message(&pool, &agent.id, "queued").await;
    set_status_raw(&pool, &agent.id, "executing").await;
    let (settle_pool, settle_id) = (pool.clone(), agent.id.clone());
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        set_status_raw(&settle_pool, &settle_id, "terminated").await;
    });

    revert(&api, &agent.id, seqs[0])
        .await
        .code(StatusCode::BAD_REQUEST, "revert_target_terminated");
    assert!(history_texts(&pool, &agent.id).await.contains("first ask"));
    let inbox = db::get_agent_inbox(&pool, &agent.id, false).await.unwrap();
    assert!(inbox.is_empty());
}

#[tokio::test]
async fn revert_rejects_bad_seq_forks_and_terminated() {
    let (api, pool, agent, _) = rewinder().await;
    revert(&api, &agent.id, 0)
        .await
        .code(StatusCode::BAD_REQUEST, "invalid_from_seq");

    let snapshot = db::get_latest_history_rowid(&pool, &agent.id)
        .await
        .unwrap();
    let fork = fork(&pool, &agent.title, &agent, snapshot).await;
    revert(&api, &fork.id, 1)
        .await
        .code(StatusCode::BAD_REQUEST, "revert_target_is_ephemeral_fork");

    // Past-the-end anchor is a valid no-op, not an error.
    assert_eq!(revert(&api, &agent.id, 999999).await.ok()["deleted"], 0);
    revert(&api, "no-such-agent", 1)
        .await
        .code(StatusCode::NOT_FOUND, "revert_target_not_found");

    set_status_raw(&pool, &agent.id, "terminated").await;
    revert(&api, &agent.id, 1)
        .await
        .code(StatusCode::BAD_REQUEST, "revert_target_terminated");
}

#[tokio::test]
async fn stale_precompaction_seq_is_rejected_without_retargeting_new_rows() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "StaleAnchor", None).await;
    let old_seqs = seed_conversation(&pool, &agent.id).await;
    let summary = ChatMessage::assistant("compacted prefix");
    db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, old_seqs[3])
        .await
        .unwrap();
    let before = history_texts(&pool, &agent.id).await;

    revert(&api, &agent.id, old_seqs[2])
        .await
        .code(StatusCode::CONFLICT, "revert_anchor_changed");
    assert_eq!(history_texts(&pool, &agent.id).await, before);
}
