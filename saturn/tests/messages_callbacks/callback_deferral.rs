//! `defer_callback_reminders` and short callback references: only the
//! responder of a pending agent callback may defer it, deferral retracts
//! exactly its own reminder, and expiry re-enters normal ping eligibility.

use crate::common::{
    callback_row, create_test_agent, create_test_callback, create_test_message, exec, fork,
    test_pool, ToolResultExt,
};
use crate::support::Tools;
use saturn::db::{self, AgentStatus, CallbackStatus, SqlitePool};
use saturn::dispatcher::ping::build_ping_payload;
use serde_json::{json, Value};

async fn needs_ping(pool: &SqlitePool, interval_secs: u64) -> usize {
    db::list_agents_needing_callback_ping(pool, interval_secs)
        .await
        .unwrap()
        .len()
}

async fn ping(pool: &SqlitePool, agent_id: &str, interval_secs: u64) -> Option<db::Message> {
    db::enqueue_callback_ping(pool, agent_id, interval_secs, build_ping_payload)
        .await
        .unwrap()
}

async fn exists(pool: &SqlitePool, message_id: &str) -> bool {
    db::get_message(pool, message_id).await.unwrap().is_some()
}

/// Asker → owner pending callback over a fresh pool.
async fn owned_callback() -> (SqlitePool, String, String, db::Callback) {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await.id;
    let owner = create_test_agent(&pool, "owner", None).await.id;
    let callback = create_test_callback(&pool, &asker, Some(&owner), 60).await;
    (pool, asker, owner, callback)
}

#[tokio::test]
async fn tool_replaces_and_clears_only_owned_pending_callback_deadline() {
    let (pool, asker, owner, callback) = owned_callback().await;
    let tools = Tools::new(&pool);
    let defer = |agent: &str, id: &str, secs: Value| {
        let args = json!({ "callback_id": id, "defer_for_secs": secs });
        let (tools, agent) = (&tools, agent.to_string());
        async move { tools.run(&agent, "defer_callback_reminders", args).await }
    };

    for seconds in [172800_i64, 60, 0] {
        let before = chrono::Utc::now().timestamp();
        let value = defer(&owner, &callback.id, json!(seconds)).await.ok();
        assert_eq!(value["callback_id"], callback.id);
        assert_eq!(value["status"], "pending");
        let deadline = &value["reminder_deferred_until"];
        if seconds == 0 {
            assert!(deadline.is_null());
        } else {
            let window = before + seconds..=chrono::Utc::now().timestamp() + seconds;
            assert!(window.contains(&deadline.as_i64().unwrap()), "{seconds}");
        }
        let listed = tools
            .run(&owner, "list_pending_callbacks", json!({}))
            .await
            .ok();
        let callbacks = &listed["inbound_obligations"]["callbacks"];
        assert_eq!(&callbacks[0]["reminder_deferred_until"], deadline);
        let current = callback_row(&pool, &callback.id).await;
        assert_eq!(current.status, CallbackStatus::Pending);
        assert_eq!(current.created_at, callback.created_at);
        assert_eq!(current.expected_wait_secs, callback.expected_wait_secs);
        assert_eq!(current.last_pinged_at, callback.last_pinged_at);
    }

    let invalid = [
        json!(-1),
        json!(0.5),
        json!("60"),
        Value::Null,
        json!(i64::MAX),
        json!(u64::MAX),
    ];
    for duration in invalid {
        defer(&owner, &callback.id, duration).await.err();
    }
    defer(&asker, &callback.id, json!(60)).await.err();
    defer(&owner, "missing", json!(60)).await.err();
    let user_ask = create_test_callback(&pool, &owner, None, 60).await;
    defer(&owner, &user_ask.id, json!(60)).await.err();
    for terminal in ["fulfilled", "failed"] {
        let sql = "UPDATE callbacks SET status = ? WHERE id = ?";
        exec(&pool, sql, &[terminal, &callback.id]).await;
        defer(&owner, &callback.id, json!(60)).await.err();
    }
}

#[tokio::test]
async fn active_deferral_retracts_exact_reminder_and_revalidates_stale_work() {
    let (pool, asker, owner, callback) = owned_callback().await;
    assert_eq!(needs_ping(&pool, 30).await, 1);
    let queued = ping(&pool, &owner, 30).await.unwrap();
    let old_ping = callback_row(&pool, &callback.id).await.last_pinged_at;

    db::defer_callback_reminders(&pool, &owner, &callback.id, 60)
        .await
        .unwrap();

    assert!(!exists(&pool, &queued.id).await);
    for _ in 0..3 {
        assert_eq!(needs_ping(&pool, 0).await, 0);
        assert!(ping(&pool, &owner, 0).await.is_none());
    }
    exec(
        &pool,
        "INSERT INTO messages (id, sender_kind, to_agent, msg_type, urgency, payload, callback_id, created_at)
         VALUES ('stale', 'system', ?, 'system', 'normal', 'obsolete reminder', ?, 0)",
        &[&owner, &callback.id],
    )
    .await;
    let claim = db::claim_idle_agent_messages(&pool, &owner, build_ping_payload)
        .await
        .unwrap();
    assert!(claim.is_none());
    assert!(!exists(&pool, "stale").await);

    let other = create_test_callback(&pool, &asker, Some(&owner), 60).await;
    let other_ping = ping(&pool, &owner, 30).await.unwrap();
    assert_eq!(other_ping.callback_id.as_deref(), Some(other.id.as_str()));
    let ordinary = create_test_message(&pool, &owner, "ordinary traffic").await;
    db::defer_callback_reminders(&pool, &owner, &callback.id, 60)
        .await
        .unwrap();
    assert!(exists(&pool, &other_ping.id).await);
    assert!(exists(&pool, &ordinary.id).await);
    let current = callback_row(&pool, &callback.id).await;
    assert_eq!(current.status, CallbackStatus::Pending);
    assert_eq!(current.last_pinged_at, old_ping);
}

#[tokio::test]
async fn expiry_and_early_clear_reuse_current_eligibility_and_normal_throttle() {
    for clear_early in [false, true] {
        let (pool, _, owner, callback) = owned_callback().await;
        db::defer_callback_reminders(&pool, &owner, &callback.id, 60)
            .await
            .unwrap();
        if clear_early {
            db::defer_callback_reminders(&pool, &owner, &callback.id, 0)
                .await
                .unwrap();
        } else {
            let sql = "UPDATE callbacks SET reminder_deferred_until = 1 WHERE id = ?";
            exec(&pool, sql, &[&callback.id]).await;
        }
        let user_wait = create_test_callback(&pool, &owner, None, 1).await;
        assert_eq!(needs_ping(&pool, 30).await, 0, "{clear_early}");
        assert!(ping(&pool, &owner, 30).await.is_none(), "{clear_early}");

        db::fulfill_callback(&pool, &user_wait.id).await.unwrap();
        db::transition_agent_status(&pool, &owner, AgentStatus::Idle, AgentStatus::Executing)
            .await
            .unwrap();
        assert!(ping(&pool, &owner, 30).await.is_none(), "{clear_early}");
        db::transition_agent_status(&pool, &owner, AgentStatus::Executing, AgentStatus::Idle)
            .await
            .unwrap();
        let work = create_test_message(&pool, &owner, "work").await;
        assert!(ping(&pool, &owner, 30).await.is_none(), "{clear_early}");
        db::mark_message_processed(&pool, &work.id).await.unwrap();

        let reminder = ping(&pool, &owner, 30).await.unwrap();
        assert_eq!(reminder.callback_id.as_deref(), Some(callback.id.as_str()));
        db::mark_message_processed(&pool, &reminder.id)
            .await
            .unwrap();
        for _ in 0..3 {
            assert_eq!(needs_ping(&pool, 30).await, 0, "{clear_early}");
            assert!(ping(&pool, &owner, 30).await.is_none(), "{clear_early}");
        }
        let status = callback_row(&pool, &callback.id).await.status;
        assert_eq!(status, CallbackStatus::Pending);
    }
}

#[tokio::test]
async fn deferral_survives_pool_reopen_without_resetting_callback() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = saturn::config::DatabaseConfig {
        path: dir
            .path()
            .join("callbacks.db")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    };
    let pool = db::create_pool(&cfg).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    let asker = create_test_agent(&pool, "asker", None).await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let callback = create_test_callback(&pool, &asker.id, Some(&owner.id), 60).await;
    let deadline = db::defer_callback_reminders(&pool, &owner.id, &callback.id, 60)
        .await
        .unwrap();
    pool.close().await;

    let pool = db::create_pool(&cfg).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    let inbound = db::list_inbound_pending_obligations(&pool, &owner.id)
        .await
        .unwrap();
    assert_eq!(inbound.len(), 1);
    assert_eq!(inbound[0].id, callback.id);
    assert_eq!(inbound[0].reminder_deferred_until, deadline);
    assert_eq!(needs_ping(&pool, 30).await, 0);
}

#[tokio::test]
async fn failed_reminder_retraction_rolls_back_deadline_update() {
    let (pool, _, owner, callback) = owned_callback().await;
    let queued = ping(&pool, &owner, 30).await.unwrap();
    exec(
        &pool,
        "CREATE TRIGGER block_reminder_delete BEFORE DELETE ON messages
         BEGIN SELECT RAISE(ABORT, 'blocked'); END",
        &[],
    )
    .await;

    let deferred = db::defer_callback_reminders(&pool, &owner, &callback.id, 60).await;

    assert!(deferred.is_err());
    let inbound = db::list_inbound_pending_obligations(&pool, &owner)
        .await
        .unwrap();
    assert!(inbound[0].reminder_deferred_until.is_none());
    assert!(exists(&pool, &queued.id).await);
}

/// Inserts a callback with a fixed id so short references are predictable.
async fn seed_callback(
    pool: &SqlitePool,
    prefix: &str,
    asker: &str,
    owner: &str,
    status: &str,
) -> String {
    let id = format!("{prefix}-0000-4000-8000-000000000000");
    exec(
        pool,
        "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at)
         VALUES (?, 'agent', ?, ?, ?, 0)",
        &[&id, asker, owner, status],
    )
    .await;
    id
}

#[tokio::test]
async fn only_owned_pending_callbacks_compete_for_short_answers_and_deferrals() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let asker = create_test_agent(&pool, "asker", None).await.id;
    let owner = create_test_agent(&pool, "owner", None).await.id;
    let mine = seed_callback(&pool, "abcd1111", &asker, &owner, "pending").await;
    let other = seed_callback(&pool, "abcd2222", &asker, &owner, "pending").await;
    let foreign = seed_callback(&pool, "abcd3333", &owner, &asker, "pending").await;
    let terminal = seed_callback(&pool, "abcd4444", &asker, &owner, "fulfilled").await;
    let failure = |tool: &'static str, args: Value| {
        let tools = &tools;
        let owner = &owner;
        async move { tools.run(owner, tool, args).await.err() }
    };

    for (reference, expected) in [
        ("abcd", "Ambiguous"),
        ("abcd3", "No pending"),
        ("abcd4", "No pending"),
        ("ffff", "No pending"),
        ("abc", "Invalid"),
        ("abc%", "Invalid"),
        ("abcd-1111", "Invalid"),
    ] {
        for tool in ["send_message", "defer_callback_reminders"] {
            let args = json!({"callback_id": reference, "payload": "wrong", "defer_for_secs": 60});
            let msg = failure(tool, args).await;
            assert!(msg.contains(expected), "{tool}: {reference}: {msg}");
        }
    }
    for (reference, diagnostic) in [
        (foreign.as_str(), "not responsible"),
        (terminal.as_str(), "already Fulfilled"),
        ("abcd1111-0000-4000-8000-000000000001", "Callback not found"),
    ] {
        let args = json!({"callback_id": reference, "payload": "wrong"});
        let msg = failure("send_message", args).await;
        assert!(msg.contains(diagnostic), "{reference}: {msg}");
    }
    let statuses: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT status, reminder_deferred_until FROM callbacks ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let pending = ("pending".to_string(), None);
    let fulfilled = ("fulfilled".to_string(), None);
    assert_eq!(
        statuses,
        [pending.clone(), pending.clone(), pending, fulfilled]
    );

    let args = json!({"callback_id": "ABCD1111-0", "defer_for_secs": 60});
    let deferred = tools
        .run(&owner, "defer_callback_reminders", args)
        .await
        .ok();
    assert_eq!(deferred["callback_id"], mine);
    assert!(deferred["reminder_deferred_until"].is_i64());
    for (reference, payload, answered) in
        [("abcd2", "received", &other), ("AbCd", "finished", &mine)]
    {
        let args = json!({"callback_id": reference, "payload": payload});
        let sent = tools.run(&owner, "send_message", args).await.ok();
        assert_eq!(&sent["callback_id"], answered, "{reference}");
    }
    let inbox = db::get_agent_inbox(&pool, &asker, false).await.unwrap();
    assert_eq!(inbox.len(), 2);
    assert!(inbox
        .iter()
        .any(|msg| msg.payload == "finished" && msg.callback_id.as_ref() == Some(&mine)));
}

#[tokio::test]
async fn fork_cannot_answer_its_bound_ask_by_prefix() {
    let pool = test_pool().await;
    let tools = Tools::new(&pool);
    let parent = create_test_agent(&pool, "parent", None).await;
    let fork = fork(&pool, "fork", &parent, None).await.id;
    let bound = seed_callback(&pool, "abcd1111", &parent.id, &fork, "pending").await;
    db::set_agent_spawn_callback_id(&pool, &fork, &bound)
        .await
        .unwrap();

    let args = json!({"callback_id": "abcd", "payload": "early"});
    let msg = tools.run(&fork, "send_message", args).await.err();

    assert!(msg.contains("forked to answer"), "{msg}");
    let status = callback_row(&pool, &bound).await.status;
    assert_eq!(status, CallbackStatus::Pending);
    let inbox = db::get_agent_inbox(&pool, &parent.id, false).await.unwrap();
    assert!(inbox.is_empty());
}
