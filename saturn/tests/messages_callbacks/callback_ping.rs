//! Callback-ping timing: zombie short-circuit (ping now), delegator grace
//! (wait `expected_wait_secs`), throttle (`last_pinged_at + ping_interval`),
//! plus the status/inbox gates.

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, create_test_message,
    empty_interrupt_map, exec, fork, scalar, test_pool,
};
use saturn::db::{self, AgentStatus, MessageSender, MessageType, SqlitePool};
use saturn::dispatcher::ping::build_ping_payload;

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Pending agent-to-agent callback `from` → `to`; returns its id.
async fn pending(pool: &SqlitePool, from: &str, to: &str, wait_secs: u64) -> String {
    let asker = MessageSender::Agent(from.to_string());
    ask_callback(pool, &asker, Some(to), wait_secs, "hey")
        .await
        .id
}

/// Pending user-facing ask raised by `agent`.
async fn ask_human(pool: &SqlitePool, agent: &str) {
    ask_callback(
        pool,
        &MessageSender::Agent(agent.to_string()),
        None,
        1,
        "choose",
    )
    .await;
}

async fn set_callback(pool: &SqlitePool, id: &str, column: &str, value: i64) {
    let sql = format!("UPDATE callbacks SET {column} = ? WHERE id = ?");
    exec(pool, &sql, &[&value.to_string(), id]).await;
}

async fn needs_ping(pool: &SqlitePool, interval_secs: u64) -> Vec<String> {
    let agents = db::list_agents_needing_callback_ping(pool, interval_secs)
        .await
        .unwrap();
    agents.into_iter().map(|a| a.id).collect()
}

async fn ping(pool: &SqlitePool, agent_id: &str) -> Option<db::Message> {
    db::enqueue_callback_ping(pool, agent_id, 30, build_ping_payload)
        .await
        .unwrap()
}

async fn claim(pool: &SqlitePool, agent_id: &str) -> Option<db::DispatchClaim> {
    db::claim_idle_agent_messages(pool, agent_id, build_ping_payload)
        .await
        .unwrap()
}

async fn exists(pool: &SqlitePool, message_id: &str) -> bool {
    db::get_message(pool, message_id).await.unwrap().is_some()
}

async fn last_pinged_at(pool: &SqlitePool, callback_id: &str) -> Option<i64> {
    callback_row(pool, callback_id).await.last_pinged_at
}

/// Requester → responder agents, both idle with empty inboxes.
async fn pair(pool: &SqlitePool) -> (String, String) {
    let requester = create_test_agent(pool, "requester", None).await.id;
    let responder = create_test_agent(pool, "responder", None).await.id;
    (requester, responder)
}

/// Zombie fork: idle + empty inbox pings at once, ignoring `expected_wait_secs`.
#[tokio::test]
async fn idle_agent_with_unfulfilled_inbound_callback_is_pinged_on_next_tick() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    pending(&pool, &requester, &responder, 3600).await;

    let ids = needs_ping(&pool, 30).await;
    assert!(ids.contains(&responder), "got: {ids:?}");
}

#[tokio::test]
async fn pinged_callback_throttled_by_ping_interval() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    let cb = pending(&pool, &requester, &responder, 0).await;

    set_callback(&pool, &cb, "last_pinged_at", now_ts() - 5).await;
    assert!(
        !needs_ping(&pool, 30).await.contains(&responder),
        "callback pinged 5s ago with 30s interval must be throttled"
    );
    set_callback(&pool, &cb, "last_pinged_at", now_ts() - 31).await;
    assert!(
        needs_ping(&pool, 30).await.contains(&responder),
        "callback pinged 31s ago with 30s interval must release the throttle"
    );
}

#[tokio::test]
async fn executing_or_busy_inbox_agent_is_not_pinged() {
    let pool = test_pool().await;
    let (requester, executing) = pair(&pool).await;
    pending(&pool, &requester, &executing, 0).await;
    db::transition_agent_status(&pool, &executing, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
    let busy = create_test_agent(&pool, "busy", None).await.id;
    pending(&pool, &requester, &busy, 0).await;
    create_test_message(&pool, &busy, "pending request").await;

    let ids = needs_ping(&pool, 30).await;
    assert!(
        !ids.contains(&executing),
        "executing agent must not be pinged"
    );
    assert!(
        !ids.contains(&busy),
        "agent with unprocessed inbox message must not be pinged"
    );
}

/// Outbound-pending delegator: no zombie short-circuit, and an overdue
/// dependency stays a wait rather than a status-update trigger.
#[tokio::test]
async fn pending_agent_reply_suppresses_reminders_even_after_estimate() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    let child = create_test_agent(&pool, "child", None).await.id;
    let inbound = pending(&pool, &requester, &responder, 3600).await;
    pending(&pool, &responder, &child, 60).await;

    assert!(
        !needs_ping(&pool, 30).await.contains(&responder),
        "responder with outbound pending must not be pinged until grace elapses"
    );
    assert!(
        ping(&pool, &responder).await.is_none(),
        "atomic reminder evaluation must honor the delegator grace period"
    );

    set_callback(&pool, &inbound, "created_at", now_ts() - 7200).await;
    assert!(
        !needs_ping(&pool, 30).await.contains(&responder),
        "an overdue dependency remains a wait, not a status-update trigger"
    );
    assert!(
        ping(&pool, &responder).await.is_none(),
        "pending dependent work must remain suppressed after the estimate"
    );
}

#[tokio::test]
async fn messages_table_has_no_legacy_from_agent_column() {
    let pool = test_pool().await;
    let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(messages)")
            .fetch_all(&pool)
            .await
            .unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.1.as_str()).collect();
    assert!(!names.contains(&"from_agent"), "got: {names:?}");
    assert!(names.contains(&"sender_kind") && names.contains(&"sender_id"));
}

/// A fork answers by taking a turn and the executor delivers its answer; a
/// ping would only teach it to reach for a tool it can't use.
#[tokio::test]
async fn ephemeral_forks_are_never_pinged() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let target = create_test_agent(&pool, "target", None).await;
    let fork = fork(&pool, &target.title, &target, None).await;
    let cb = pending(&pool, &asker.id, &fork.id, 3600).await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb)
        .await
        .unwrap();

    let ids = needs_ping(&pool, 30).await;
    assert!(!ids.contains(&fork.id), "fork pinged: {ids:?}");
}

#[tokio::test]
async fn callback_ping_enqueues_and_marks_current_pending_callback_together() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    let cb = pending(&pool, &requester, &responder, 3600).await;

    let message = ping(&pool, &responder)
        .await
        .expect("current pending callback must enqueue a reminder");
    assert_eq!(message.to_agent, responder);
    assert_eq!(message.msg_type, MessageType::System);
    assert_eq!(message.callback_id.as_deref(), Some(cb.as_str()));
    assert!(
        last_pinged_at(&pool, &cb).await.is_some(),
        "committed reminder must mark its callback"
    );
}

#[tokio::test]
async fn fulfilled_callback_cannot_enqueue_or_mark_a_stale_reminder() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    let cb = pending(&pool, &requester, &responder, 3600).await;

    assert!(db::fulfill_callback(&pool, &cb).await.unwrap());
    assert!(ping(&pool, &responder).await.is_none());
    assert!(
        last_pinged_at(&pool, &cb).await.is_none(),
        "stale reminder evaluation must not mutate a fulfilled callback"
    );
    let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND msg_type = 'system'";
    let system_messages: i64 = scalar(&pool, sql, &[&responder]).await;
    assert_eq!(system_messages, 0, "fulfilled callback must not enqueue");
}

/// Two single-connection pools on one WAL file, migrated through the first.
async fn wal_pools() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("callbacks.db"))
        .create_if_missing(true)
        .foreign_keys(true);
    let open = || {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
    };
    let first = open().await.unwrap();
    exec(&first, "PRAGMA journal_mode = WAL", &[]).await;
    db::run_migrations(&first).await.unwrap();
    let second = open().await.unwrap();
    (dir, first, second)
}

#[tokio::test]
async fn callback_request_publication_rolls_back_the_production_writer_on_message_failure() {
    let (_dir, writer, observer) = wal_pools().await;
    let (requester, responder) = pair(&writer).await;
    exec(
        &writer,
        "CREATE TRIGGER reject_callback_request
         AFTER INSERT ON messages WHEN NEW.msg_type = 'callback_request'
         BEGIN SELECT RAISE(ABORT, 'reject callback request'); END",
        &[],
    )
    .await;

    let published = db::create_callback_request_message(
        &writer,
        &MessageSender::Agent(requester),
        &responder,
        30,
        None,
        db::Urgency::Normal,
        "real request",
        None,
    )
    .await;
    assert!(published.is_err(), "the trigger must abort publication");

    let sql = "SELECT COUNT(*) FROM callbacks WHERE to_agent = ?";
    let callbacks: i64 = scalar(&observer, sql, &[&responder]).await;
    assert_eq!(callbacks, 0, "no callback may outlive its failed request");
    let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND msg_type = 'callback_request'";
    let requests: i64 = scalar(&observer, sql, &[&responder]).await;
    assert_eq!(requests, 0, "the failed publication must leave no request");
}

#[tokio::test]
async fn actual_failure_writer_prevents_a_following_ping_in_two_connection_wal() {
    let (_dir, terminator, pinger) = wal_pools().await;
    let (requester, responder) = pair(&terminator).await;
    pending(&terminator, &requester, &responder, 30).await;

    let failed = db::fail_pending_obligations(
        &terminator,
        &responder,
        db::ObligationFailReason::Terminated,
        &empty_interrupt_map(),
    )
    .await
    .unwrap();
    assert_eq!(
        failed.len(),
        1,
        "the failure writer must select the callback"
    );
    assert!(
        ping(&pinger, &responder).await.is_none(),
        "a ping after the failure commit must not see a pending callback"
    );
}

#[tokio::test]
async fn never_pinged_callback_precedes_an_older_callback_repeat() {
    let pool = test_pool().await;
    let (requester, responder) = pair(&pool).await;
    let first = pending(&pool, &requester, &responder, 0).await;
    let second = pending(&pool, &requester, &responder, 0).await;
    set_callback(&pool, &first, "created_at", now_ts() - 120).await;

    let first_reminder = ping(&pool, &responder)
        .await
        .expect("oldest never-pinged callback");
    assert_eq!(first_reminder.callback_id.as_deref(), Some(first.as_str()));
    db::mark_message_processed(&pool, &first_reminder.id)
        .await
        .unwrap();
    set_callback(&pool, &first, "last_pinged_at", now_ts() - 31).await;

    let second_reminder = ping(&pool, &responder)
        .await
        .expect("never-pinged callback must not be starved by a repeat");
    assert_eq!(
        second_reminder.callback_id.as_deref(),
        Some(second.as_str()),
        "never-pinged obligations must precede due reminder repeats"
    );
}

/// Asker → responder callback with a queued reminder beside an ordinary
/// system notice; the request message (when published) is already consumed.
struct Reminded {
    pool: SqlitePool,
    asker: String,
    responder: String,
    callback: String,
    reminder: String,
    ordinary: String,
}

async fn reminded(via_request_message: bool) -> Reminded {
    let pool = test_pool().await;
    let (asker, responder) = pair(&pool).await;
    let callback = if via_request_message {
        let (callback, request) = db::create_callback_request_message(
            &pool,
            &MessageSender::Agent(asker.clone()),
            &responder,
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
        callback.id
    } else {
        pending(&pool, &asker, &responder, 30).await
    };
    let reminder = ping(&pool, &responder)
        .await
        .expect("responder reminder")
        .id;
    let notice = db::NewMessage {
        msg_type: MessageType::System,
        ..db::NewMessage::new(&MessageSender::System, &responder, "ordinary system notice")
    };
    let ordinary = db::create_message(&pool, notice).await.unwrap().id;
    Reminded {
        pool,
        asker,
        responder,
        callback,
        reminder,
        ordinary,
    }
}

#[tokio::test]
async fn fail_outgoing_asks_retracts_responder_reminder_before_failure_turn() {
    let r = reminded(true).await;

    let failed = db::fail_outgoing_asks(&r.pool, &r.asker).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].id, r.callback);
    assert!(
        !exists(&r.pool, &r.reminder).await,
        "failing the ask must atomically retract its responder reminder"
    );
    let failure = db::get_next_message(&r.pool, &r.responder, None)
        .await
        .unwrap()
        .expect("failure notice");
    assert_eq!(failure.msg_type, MessageType::CallbackFailed);
    db::mark_message_processed(&r.pool, &failure.id)
        .await
        .unwrap();
    let next = db::get_next_message(&r.pool, &r.responder, None)
        .await
        .unwrap()
        .expect("ordinary system message remains");
    assert_eq!(next.id, r.ordinary);
}

#[tokio::test]
async fn direct_callback_failure_retracts_only_its_linked_reminder() {
    let r = reminded(false).await;

    db::fail_callback(&r.pool, &r.callback, "message_deleted")
        .await
        .unwrap();

    assert!(!exists(&r.pool, &r.reminder).await);
    assert!(exists(&r.pool, &r.ordinary).await);
}

#[tokio::test]
async fn failing_responder_obligations_retracts_only_linked_reminders() {
    let r = reminded(false).await;

    let failed = db::fail_pending_obligations(
        &r.pool,
        &r.responder,
        db::ObligationFailReason::Terminated,
        &empty_interrupt_map(),
    )
    .await
    .unwrap();

    assert_eq!(failed.len(), 1);
    assert!(!exists(&r.pool, &r.reminder).await);
    assert!(exists(&r.pool, &r.ordinary).await);
}

#[tokio::test]
async fn human_wait_never_enqueues_or_advances_a_reminder_timestamp() {
    let pool = test_pool().await;
    let (parent, recipient) = pair(&pool).await;
    let inbound = pending(&pool, &parent, &recipient, 1).await;
    ask_human(&pool, &recipient).await;
    exec(&pool, "UPDATE callbacks SET created_at = 1", &[]).await;

    for _ in 0..3 {
        assert!(needs_ping(&pool, 1).await.is_empty());
        assert!(ping(&pool, &recipient).await.is_none());
    }
    assert!(last_pinged_at(&pool, &inbound).await.is_none());
}

#[tokio::test]
async fn stale_ready_snapshot_cannot_enqueue_for_a_busy_recipient() {
    let pool = test_pool().await;
    let (parent, recipient) = pair(&pool).await;
    let callback = pending(&pool, &parent, &recipient, 1).await;
    assert!(!needs_ping(&pool, 1).await.is_empty());

    for status in [
        AgentStatus::Executing,
        AgentStatus::Reconnecting,
        AgentStatus::Errored,
        AgentStatus::Terminated,
    ] {
        let sql = "UPDATE agents SET status = ? WHERE id = ?";
        exec(&pool, sql, &[status.as_str(), &recipient]).await;
        assert!(ping(&pool, &recipient).await.is_none(), "{status:?}");
    }
    assert!(last_pinged_at(&pool, &callback).await.is_none());
}

#[tokio::test]
async fn real_traffic_discards_reminder_without_closing_or_resetting_its_callback() {
    let pool = test_pool().await;
    let (parent, recipient) = pair(&pool).await;
    let callback = pending(&pool, &parent, &recipient, 1).await;
    let reminder = ping(&pool, &recipient).await.unwrap();
    let timestamp = last_pinged_at(&pool, &callback).await;
    let traffic = create_test_message(&pool, &recipient, "real work").await;

    let claimed = claim(&pool, &recipient).await.unwrap();

    assert_eq!(claimed.messages()[0].id, traffic.id);
    assert!(!exists(&pool, &reminder.id).await);
    let current = callback_row(&pool, &callback).await;
    assert_eq!(current.status, db::CallbackStatus::Pending);
    assert_eq!(current.last_pinged_at, timestamp);
    assert!(claim(&pool, &recipient).await.is_none());
}

#[tokio::test]
async fn copied_reminder_resolved_before_idle_claim_stays_silent() {
    let pool = test_pool().await;
    let (parent, recipient) = pair(&pool).await;
    let callback = pending(&pool, &parent, &recipient, 1).await;
    let reminder = ping(&pool, &recipient).await.unwrap();
    let stale_copy = db::get_next_message_batch(&pool, &recipient, None)
        .await
        .unwrap();
    assert_eq!(stale_copy[0].id, reminder.id);

    assert!(db::fulfill_callback(&pool, &callback).await.unwrap());

    assert!(claim(&pool, &recipient).await.is_none());
    assert_eq!(agent_row(&pool, &recipient).await.status, AgentStatus::Idle);
}

#[tokio::test]
async fn idle_claim_refreshes_exact_owned_reminder_and_excludes_new_waits() {
    let pool = test_pool().await;
    let (parent, recipient) = pair(&pool).await;
    let callback = pending(&pool, &parent, &recipient, 1).await;
    let reminder = ping(&pool, &recipient).await.unwrap();
    let sql = "UPDATE messages SET payload = 'obsolete' WHERE id = ?";
    exec(&pool, sql, &[&reminder.id]).await;

    let claimed = claim(&pool, &recipient).await.unwrap();
    let payload = &claimed.messages()[0].payload;
    assert!(payload.contains(&callback));
    assert!(payload.contains("end this turn quietly"));
    let status = agent_row(&pool, &recipient).await.status;
    assert_eq!(status, AgentStatus::Executing);

    db::transition_turn_end_to_idle(&pool, &recipient)
        .await
        .unwrap();
    ask_human(&pool, &recipient).await;
    assert!(claim(&pool, &recipient).await.is_none());
    assert!(!exists(&pool, &reminder.id).await);
}
