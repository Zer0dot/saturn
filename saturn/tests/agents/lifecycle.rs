//! Regression tests for `lifecycle::terminate` interrupt-signaling.
//!
//! When `terminate` flips an Executing agent to Terminated, it must also
//! signal the agent's interrupt watch channel — otherwise the in-flight
//! executor task keeps running through its current LLM round, completing
//! every queued tool call (orphan-spawning and stray-messaging being the
//! observed symptoms). The signaled cause is always `InterruptCause::Terminated`
//! so the executor knows to halt without writing a tombstone "[Turn ..."
//! entry into the (now-final) history.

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

    // Insert a watch sender for the agent (mirrors what the dispatcher does
    // when it spawns the executor task). Retain the receiver so we can
    // observe the signal.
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
    // An errored agent (e.g. a skill scout wedged on model resolution) must be
    // terminatable: the forced transition isn't pinned to idle/executing, so it
    // moves errored → terminated rather than failing as not-transitioned.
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
    // Idempotency: a second terminate reports `transitioned = false`, which the
    // API layer maps to a 409 `already_terminated`. The forced transition must
    // not resurrect that path into a spurious success.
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
    // Idle agents don't have a watch::Sender in the InterruptMap (the
    // dispatcher only inserts one when it spawns the executor). `terminate`
    // must still succeed and clean the row; the signal call is a no-op.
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
