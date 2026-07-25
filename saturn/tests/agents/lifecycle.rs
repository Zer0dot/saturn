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
async fn terminate_fails_outgoing_asks_and_notifies_persistent_responder() {
    // Terminating an asker mid-ask must fail the callback so the responder
    // doesn't work for (and deliver to) a dead inbox; the responder lives on.
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(asker.id.clone()),
        Some(&responder.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();

    let outcome = saturn::lifecycle::terminate(&pool, &events_tx, &ws, &imap, &asker.id, "forced")
        .await
        .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(
        outcome.outgoing_asks_failed, 1,
        "the asker's pending outgoing ask must be failed"
    );

    let cb_after = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(cb_after.status, db::CallbackStatus::Failed);
    assert_eq!(cb_after.fail_reason.as_deref(), Some("asker_terminated"));

    let inbox = db::get_agent_inbox(&pool, &responder.id, false)
        .await
        .unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == db::MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(cb.id.as_str())),
        "responder must get a callback_failed inbox notice"
    );

    let mut saw_failed_sse = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::CallbackFailed { id, reason } = ev {
            if id == cb.id && reason == "asker_terminated" {
                saw_failed_sse = true;
            }
        }
    }
    assert!(
        saw_failed_sse,
        "CallbackFailed SSE must carry asker_terminated"
    );

    let responder_after = db::get_agent(&pool, &responder.id).await.unwrap().unwrap();
    assert_eq!(
        responder_after.status,
        AgentStatus::Idle,
        "a persistent responder must not cascade-terminate"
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
