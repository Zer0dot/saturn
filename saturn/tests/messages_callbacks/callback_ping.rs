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
        &db::MessageSender::Agent(requester.to_string()),
        Some(responder),
        expected_wait_secs,
        None,
        Some("hey"),
        None,
        None,
        None,
        None,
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
async fn get_pending_callback_details_returns_first_ping_immediately() {
    // Details query must also surface a zombie's callback on the first pass.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;

    let details = db::get_pending_callback_details(&pool, &responder.id, 30)
        .await
        .unwrap();
    assert!(
        details.iter().any(|(id, _, _)| id == &cb_id),
        "pending callback must surface in details on first tick (got: {:?})",
        details
    );
}

#[tokio::test]
async fn delegator_with_outbound_pending_is_not_pinged_until_grace_elapses() {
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
        agents.iter().any(|a| a.id == responder.id),
        "responder must be pinged once delegator grace elapses"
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
async fn get_pending_callback_details_respects_delegator_grace() {
    // Details must hide the inbound during delegator grace, surface it after.
    let pool = crate::common::test_pool().await;
    let requester = crate::common::create_test_agent(&pool, "requester", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let child = crate::common::create_test_agent(&pool, "child", None).await;
    let inbound_id = insert_pending_callback(&pool, &requester.id, &responder.id, 3600).await;
    insert_pending_callback(&pool, &responder.id, &child.id, 60).await;

    let details = db::get_pending_callback_details(&pool, &responder.id, 30)
        .await
        .unwrap();
    assert!(
        !details.iter().any(|(id, _, _)| id == &inbound_id),
        "details must hide the inbound callback while outbound is pending and grace is in effect"
    );

    let far_past = now_ts() - 7200;
    sqlx::query("UPDATE callbacks SET created_at = ? WHERE id = ?")
        .bind(far_past)
        .bind(&inbound_id)
        .execute(&pool)
        .await
        .unwrap();
    let details = db::get_pending_callback_details(&pool, &responder.id, 30)
        .await
        .unwrap();
    assert!(
        details.iter().any(|(id, _, _)| id == &inbound_id),
        "details must surface the callback once delegator grace elapses"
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
