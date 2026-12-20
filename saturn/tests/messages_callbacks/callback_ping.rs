//! Callback-ping timing: zombie short-circuit (ping now), delegator grace
//! (wait `expected_wait_secs`), throttle (`last_pinged_at + ping_interval`),
//! plus the status/inbox gates.

use saturn::db::{self, AgentStatus};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Insert a pending callback requester → responder with an explicit wait.
async fn insert_pending_callback(
    pool: &db::SqlitePool,
    requester: &str,
    responder: &str,
    expected_wait_secs: u64,
) -> String {
    let cb = db::create_callback(
        pool,
        db::NewCallback {
            question: Some("hey"),
            ..db::NewCallback::new(
                &db::MessageSender::Agent(requester.to_string()),
                Some(responder),
                expected_wait_secs,
            )
        },
    )
    .await
    .unwrap();
    cb.id
}

#[tokio::test]
async fn idle_agent_with_unfulfilled_inbound_callback_is_pinged_on_next_tick() {
    // Zombie fork: idle+empty inbox pings immediately, ignoring expected_wait_secs.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;

    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    assert!(
        ids.contains(&responder.id.as_str()),
        "idle agent with pending inbound callback must be pinged on next tick regardless of expected_wait_secs (got: {:?})",
        ids
    );
}

#[tokio::test]
async fn pinged_callback_throttled_by_ping_interval() {
    // After a recent ping the agent must not return until ping_interval elapses.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb_id = insert_pending_callback(&pool, &requester.id, &responder.id, 0).await;

    let recent = now_ts() - 5;
    sqlx::query("UPDATE callbacks SET last_pinged_at = ? WHERE id = ?")
        .bind(recent)
        .bind(&cb_id)
        .execute(&pool)
        .await
        .unwrap();
    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        !agents.iter().any(|a| a.id == responder.id),
        "callback pinged 5s ago with 30s interval must be throttled"
    );

    let old = now_ts() - 31;
    sqlx::query("UPDATE callbacks SET last_pinged_at = ? WHERE id = ?")
        .bind(old)
        .bind(&cb_id)
        .execute(&pool)
        .await
        .unwrap();
    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        agents.iter().any(|a| a.id == responder.id),
        "callback pinged 31s ago with 30s interval must release the throttle"
    );
}

#[tokio::test]
async fn executing_agent_with_pending_callback_is_not_pinged() {
    // Status gate: a currently-executing agent must never be pinged.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    insert_pending_callback(&pool, &requester.id, &responder.id, 0).await;

    db::transition_agent_status(
        &pool,
        &responder.id,
        AgentStatus::Idle,
        AgentStatus::Executing,
    )
    .await
    .unwrap();

    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        !agents.iter().any(|a| a.id == responder.id),
        "executing agent must not be pinged"
    );
}

#[tokio::test]
async fn idle_agent_with_unprocessed_message_is_not_pinged() {
    // Inbox gate: don't ping while the inbox still has work for the agent.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    insert_pending_callback(&pool, &requester.id, &responder.id, 0).await;
    crate::common::create_test_message(&pool, &responder.id, "pending request").await;

    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        !agents.iter().any(|a| a.id == responder.id),
        "agent with unprocessed inbox message must not be pinged"
    );
}

#[tokio::test]
async fn pending_agent_reply_suppresses_reminders_even_after_estimate() {
    // Outbound-pending delegator: no zombie short-circuit, waits expected_wait_secs.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let child = crate::common::create_test_agent(&pool, "child", None).await;
    let inbound_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;
    insert_pending_callback(&pool, &responder.id, &child.id, 60).await;

    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        !agents.iter().any(|a| a.id == responder.id),
        "responder with outbound pending must not be pinged until grace elapses"
    );

    // Backdate the inbound `created_at` so created_at+expected_wait_secs <= now.
    let far_past = now_ts() - 7200;
    sqlx::query("UPDATE callbacks SET created_at = ? WHERE id = ?")
        .bind(far_past)
        .bind(&inbound_id)
        .execute(&pool)
        .await
        .unwrap();
    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    assert!(
        !agents.iter().any(|a| a.id == responder.id),
        "an overdue dependency remains a wait, not a status-update trigger"
    );
}

#[tokio::test]
async fn messages_table_has_no_legacy_from_agent_column() {
    // Re-adding messages.from_agent would resurrect the dual-write contract.
    let pool = crate::common::test_pool().await;
    let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(messages)")
            .fetch_all(&pool)
            .await
            .unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.1.as_str()).collect();
    assert!(
        !names.contains(&"from_agent"),
        "messages table must not have a from_agent column (got: {:?})",
        names
    );
    assert!(
        names.contains(&"sender_kind") && names.contains(&"sender_id"),
        "messages table must still carry sender_kind + sender_id"
    );
}

#[tokio::test]
async fn enqueue_suppresses_pending_agent_wait_past_estimate() {
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let child = crate::common::create_test_agent(&pool, "child", None).await;
    let inbound_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;
    insert_pending_callback(&pool, &responder.id, &child.id, 60).await;

    assert!(
        enqueue_callback_ping(&pool, &responder.id).await.is_none(),
        "atomic reminder evaluation must honor the delegator grace period"
    );

    let far_past = now_ts() - 7200;
    sqlx::query("UPDATE callbacks SET created_at = ? WHERE id = ?")
        .bind(far_past)
        .bind(&inbound_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        enqueue_callback_ping(&pool, &responder.id).await.is_none(),
        "pending dependent work must remain suppressed after the estimate"
    );
}

/// A fork answers by taking a turn, and its answer is delivered by the
/// executor — a ping would only teach it to reach for a tool it can't use.
#[tokio::test]
async fn ephemeral_forks_are_never_pinged() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        &target.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &target.id,
        None,
    )
    .await
    .unwrap();
    let cb_id = insert_pending_callback(&pool, &asker.id, &fork.id, 3600).await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb_id)
        .await
        .unwrap();

    let agents = db::list_agents_needing_callback_ping(&pool, 30)
        .await
        .unwrap();
    let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    assert!(
        !ids.contains(&fork.id.as_str()),
        "an ephemeral fork must never be pinged (got: {ids:?})"
    );
}

async fn enqueue_callback_ping(pool: &db::SqlitePool, agent_id: &str) -> Option<db::Message> {
    db::enqueue_callback_ping(
        pool,
        agent_id,
        30,
        saturn::dispatcher::ping::build_ping_payload,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn callback_ping_enqueues_and_marks_current_pending_callback_together() {
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let callback_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;

    let message = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("current pending callback must enqueue a reminder");
    assert_eq!(message.to_agent, responder.id);
    assert_eq!(message.msg_type, db::MessageType::System);
    assert_eq!(message.callback_id.as_deref(), Some(callback_id.as_str()));

    let last_pinged_at: Option<i64> =
        sqlx::query_scalar("SELECT last_pinged_at FROM callbacks WHERE id = ?")
            .bind(&callback_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        last_pinged_at.is_some(),
        "committed reminder must mark its callback"
    );
}

#[tokio::test]
async fn fulfilled_callback_cannot_enqueue_or_mark_a_stale_reminder() {
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let callback_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;

    assert!(db::fulfill_callback(&pool, &callback_id).await.unwrap());
    assert!(
        enqueue_callback_ping(&pool, &responder.id).await.is_none(),
        "a fulfillment committed before reminder evaluation must be a no-op"
    );

    let last_pinged_at: Option<i64> =
        sqlx::query_scalar("SELECT last_pinged_at FROM callbacks WHERE id = ?")
            .bind(&callback_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        last_pinged_at.is_none(),
        "stale reminder evaluation must not mutate a fulfilled callback"
    );
    let system_messages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND msg_type = 'system'",
    )
    .bind(&responder.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        system_messages, 0,
        "fulfilled callback must not enqueue a reminder"
    );
}

async fn wal_pool(path: &std::path::Path) -> db::SqlitePool {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn callback_request_publication_rolls_back_the_production_writer_on_message_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("callbacks.db");
    let writer = wal_pool(&path).await;
    sqlx::query("PRAGMA journal_mode = WAL")
        .execute(&writer)
        .await
        .unwrap();
    db::run_migrations(&writer).await.unwrap();
    let observer = wal_pool(&path).await;
    let requester = crate::common::create_test_agent(&writer, "requester", None).await;
    let responder = crate::common::create_test_agent(&writer, "responder", None).await;

    sqlx::query(
        "CREATE TRIGGER reject_callback_request
         AFTER INSERT ON messages WHEN NEW.msg_type = 'callback_request'
         BEGIN SELECT RAISE(ABORT, 'reject callback request'); END",
    )
    .execute(&writer)
    .await
    .unwrap();

    let published = db::create_callback_request_message(
        &writer,
        &db::MessageSender::Agent(requester.id.clone()),
        &responder.id,
        30,
        None,
        db::Urgency::Normal,
        "real request",
        None,
    )
    .await;
    assert!(
        published.is_err(),
        "the request-message trigger must abort publication"
    );

    let callbacks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM callbacks WHERE to_agent = ?")
        .bind(&responder.id)
        .fetch_one(&observer)
        .await
        .unwrap();
    let requests: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND msg_type = 'callback_request'",
    )
    .bind(&responder.id)
    .fetch_one(&observer)
    .await
    .unwrap();
    assert_eq!(
        callbacks, 0,
        "the public writer must not leave a callback without its request"
    );
    assert_eq!(
        requests, 0,
        "the failed publication must leave no request message"
    );
}

#[tokio::test]
async fn actual_failure_writer_prevents_a_following_ping_in_two_connection_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("callbacks.db");
    let terminator = wal_pool(&path).await;
    sqlx::query("PRAGMA journal_mode = WAL")
        .execute(&terminator)
        .await
        .unwrap();
    db::run_migrations(&terminator).await.unwrap();
    let pinger = wal_pool(&path).await;
    let requester = crate::common::create_test_agent(&terminator, "requester", None).await;
    let responder = crate::common::create_test_agent(&terminator, "responder", None).await;
    insert_pending_callback(&terminator, &requester.id, &responder.id, 30).await;

    let failed = db::fail_pending_obligations(
        &terminator,
        &responder.id,
        db::ObligationFailReason::Terminated,
        &crate::common::empty_interrupt_map(),
    )
    .await
    .unwrap();
    assert_eq!(
        failed.len(),
        1,
        "the production failure writer must select the pending callback"
    );
    assert!(
        enqueue_callback_ping(&pinger, &responder.id)
            .await
            .is_none(),
        "a ping after the actual failure commit must not see a pending callback"
    );
}

#[tokio::test]
async fn never_pinged_callback_precedes_an_older_callback_repeat() {
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let first = insert_pending_callback(&pool, &requester.id, &responder.id, 0).await;
    let second = insert_pending_callback(&pool, &requester.id, &responder.id, 0).await;
    sqlx::query("UPDATE callbacks SET created_at = ? WHERE id = ?")
        .bind(now_ts() - 120)
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();

    let first_reminder = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("oldest never-pinged callback");
    assert_eq!(first_reminder.callback_id.as_deref(), Some(first.as_str()));
    db::mark_message_processed(&pool, &first_reminder.id)
        .await
        .unwrap();
    sqlx::query("UPDATE callbacks SET last_pinged_at = ? WHERE id = ?")
        .bind(now_ts() - 31)
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();

    let second_reminder = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("never-pinged callback must not be starved by a repeat");
    assert_eq!(
        second_reminder.callback_id.as_deref(),
        Some(second.as_str()),
        "never-pinged obligations must precede due reminder repeats"
    );
}

#[tokio::test]
async fn fail_outgoing_asks_retracts_responder_reminder_before_failure_turn() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let (callback, request) = db::create_callback_request_message(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        &responder.id,
        30,
        None,
        db::Urgency::Normal,
        "answer this",
        None,
    )
    .await
    .unwrap();
    db::mark_message_processed(&pool, &request.id)
        .await
        .unwrap();
    let reminder = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("responder reminder");
    let ordinary = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &responder.id,
                "ordinary system notice",
            )
        },
    )
    .await
    .unwrap();

    let failed = db::fail_outgoing_asks(&pool, &asker.id).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].id, callback.id);
    assert!(
        db::get_message(&pool, &reminder.id)
            .await
            .unwrap()
            .is_none(),
        "failing the ask must atomically retract its responder reminder"
    );

    let failure = db::get_next_message(&pool, &responder.id, None)
        .await
        .unwrap()
        .expect("failure notice");
    assert_eq!(failure.msg_type, db::MessageType::CallbackFailed);
    db::mark_message_processed(&pool, &failure.id)
        .await
        .unwrap();
    let next = db::get_next_message(&pool, &responder.id, None)
        .await
        .unwrap()
        .expect("ordinary system message remains");
    assert_eq!(next.id, ordinary.id);
}

#[tokio::test]
async fn direct_callback_failure_retracts_only_its_linked_reminder() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let callback_id = insert_pending_callback(&pool, &asker.id, &responder.id, 30).await;
    let reminder = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("responder reminder");
    let ordinary = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &responder.id,
                "ordinary system notice",
            )
        },
    )
    .await
    .unwrap();

    db::fail_callback(&pool, &callback_id, "message_deleted")
        .await
        .unwrap();

    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
    assert!(db::get_message(&pool, &ordinary.id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn failing_responder_obligations_retracts_only_linked_reminders() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    insert_pending_callback(&pool, &asker.id, &responder.id, 30).await;
    let reminder = enqueue_callback_ping(&pool, &responder.id)
        .await
        .expect("responder reminder");
    let ordinary = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::System,
            ..db::NewMessage::new(
                &db::MessageSender::System,
                &responder.id,
                "ordinary system notice",
            )
        },
    )
    .await
    .unwrap();

    let failed = db::fail_pending_obligations(
        &pool,
        &responder.id,
        db::ObligationFailReason::Terminated,
        &crate::common::empty_interrupt_map(),
    )
    .await
    .unwrap();

    assert_eq!(failed.len(), 1);
    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
    assert!(db::get_message(&pool, &ordinary.id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn human_wait_never_enqueues_or_advances_a_reminder_timestamp() {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let inbound = insert_pending_callback(&pool, &parent.id, &recipient.id, 1).await;
    db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("choose"),
            ..db::NewCallback::new(&db::MessageSender::Agent(recipient.id.clone()), None, 1)
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE callbacks SET created_at = 1")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..3 {
        assert!(db::list_agents_needing_callback_ping(&pool, 1)
            .await
            .unwrap()
            .is_empty());
        assert!(enqueue_callback_ping(&pool, &recipient.id).await.is_none());
    }
    assert!(db::get_callback(&pool, &inbound)
        .await
        .unwrap()
        .unwrap()
        .last_pinged_at
        .is_none());
}

#[tokio::test]
async fn stale_ready_snapshot_cannot_enqueue_for_a_busy_recipient() {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let callback = insert_pending_callback(&pool, &parent.id, &recipient.id, 1).await;
    assert!(!db::list_agents_needing_callback_ping(&pool, 1)
        .await
        .unwrap()
        .is_empty());
    for status in [
        AgentStatus::Executing,
        AgentStatus::Reconnecting,
        AgentStatus::Errored,
        AgentStatus::Terminated,
    ] {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(&recipient.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(enqueue_callback_ping(&pool, &recipient.id).await.is_none());
    }
    assert!(db::get_callback(&pool, &callback)
        .await
        .unwrap()
        .unwrap()
        .last_pinged_at
        .is_none());
}

#[tokio::test]
async fn real_traffic_discards_reminder_without_closing_or_resetting_its_callback() {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let callback = insert_pending_callback(&pool, &parent.id, &recipient.id, 1).await;
    let reminder = enqueue_callback_ping(&pool, &recipient.id).await.unwrap();
    let timestamp = db::get_callback(&pool, &callback)
        .await
        .unwrap()
        .unwrap()
        .last_pinged_at;
    let traffic = crate::common::create_test_message(&pool, &recipient.id, "real work").await;
    let claim = db::claim_idle_agent_messages(
        &pool,
        &recipient.id,
        saturn::dispatcher::ping::build_ping_payload,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(claim.messages()[0].id, traffic.id);
    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
    let current = db::get_callback(&pool, &callback).await.unwrap().unwrap();
    assert_eq!(current.status, db::CallbackStatus::Pending);
    assert_eq!(current.last_pinged_at, timestamp);
    assert!(db::claim_idle_agent_messages(
        &pool,
        &recipient.id,
        saturn::dispatcher::ping::build_ping_payload
    )
    .await
    .unwrap()
    .is_none());
}

#[tokio::test]
async fn copied_reminder_resolved_before_idle_claim_stays_silent() {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let callback = insert_pending_callback(&pool, &parent.id, &recipient.id, 1).await;
    let reminder = enqueue_callback_ping(&pool, &recipient.id).await.unwrap();
    let stale_copy = db::get_next_message_batch(&pool, &recipient.id, None)
        .await
        .unwrap();
    assert_eq!(stale_copy[0].id, reminder.id);
    assert!(db::fulfill_callback(&pool, &callback).await.unwrap());
    assert!(db::claim_idle_agent_messages(
        &pool,
        &recipient.id,
        saturn::dispatcher::ping::build_ping_payload
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(
        db::get_agent(&pool, &recipient.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Idle
    );
}

#[tokio::test]
async fn idle_claim_refreshes_exact_owned_reminder_and_excludes_new_waits() {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let callback = insert_pending_callback(&pool, &parent.id, &recipient.id, 1).await;
    let reminder = enqueue_callback_ping(&pool, &recipient.id).await.unwrap();
    sqlx::query("UPDATE messages SET payload = 'obsolete' WHERE id = ?")
        .bind(&reminder.id)
        .execute(&pool)
        .await
        .unwrap();
    let claim = db::claim_idle_agent_messages(
        &pool,
        &recipient.id,
        saturn::dispatcher::ping::build_ping_payload,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(claim.messages()[0].payload.contains(&callback));
    assert!(claim.messages()[0]
        .payload
        .contains("end this turn quietly"));
    assert_eq!(
        db::get_agent(&pool, &recipient.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Executing
    );
    db::transition_turn_end_to_idle(&pool, &recipient.id)
        .await
        .unwrap();
    db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("choose"),
            ..db::NewCallback::new(&db::MessageSender::Agent(recipient.id.clone()), None, 1)
        },
    )
    .await
    .unwrap();
    assert!(db::claim_idle_agent_messages(
        &pool,
        &recipient.id,
        saturn::dispatcher::ping::build_ping_payload
    )
    .await
    .unwrap()
    .is_none());
    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
}
