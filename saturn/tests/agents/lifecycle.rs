//! Regression tests for `lifecycle::terminate` interrupt-signaling.
//!
//! Terminating an Executing agent must signal its interrupt watch channel, or
//! the in-flight executor finishes its LLM round and every queued tool call
//! (orphan spawns, stray messages). Cause is always `InterruptCause::Terminated`
//! so the executor halts without writing a tombstone into the final history.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use tokio::sync::{broadcast, watch};

#[tokio::test]
async fn terminate_signals_terminated_cause_for_executing_agent() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    // Mirror the dispatcher's watch-sender insert; keep rx to observe the signal.
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent.id.clone(), tx);

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(outcome.transitioned);

    assert!(
        rx.has_changed().unwrap(),
        "watch channel must report a change after terminate"
    );
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::Terminated),
        "terminate always signals Terminated — no caller-supplied cause"
    );

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn terminate_succeeds_from_errored_status() {
    // Errored agents must be terminatable, not just idle/executing ones.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "errored-fork", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Errored)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(
        outcome.transitioned,
        "terminate must move an errored agent to terminated"
    );

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn terminate_is_noop_when_already_terminated() {
    // Idempotent: second terminate reports transitioned=false (API maps to 409).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "twice", None).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let first = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(first.transitioned);

    let second = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(
        !second.transitioned,
        "second terminate is a no-op on an already-terminated agent"
    );
}

#[tokio::test]
async fn terminate_is_noop_when_agent_has_no_interrupt_channel() {
    // Idle agents have no InterruptMap entry; terminate succeeds with a no-op signal.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "idle-victim", None).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &agent.id, "test")
        .await
        .unwrap();
    assert!(outcome.transitioned);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Terminated);
}
