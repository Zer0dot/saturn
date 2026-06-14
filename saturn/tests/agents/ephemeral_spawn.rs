//! Tests for `auto_terminate_after_callback`:
//! - DB flag round-trip and spawn_callback_id pinning
//! - lifecycle::terminate helper transitions state and emits AgentTerminated
//! - lifecycle::maybe_auto_terminate_after_callback fires only on the matching
//!   spawn callback (not unrelated callbacks, not when flag is false)

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use tokio::sync::{broadcast, watch};

use crate::common::{create_test_callback, test_pool};

#[tokio::test]
async fn create_agent_stores_auto_terminate_flag() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "ephemeral", None, None, None, None, None, None, true)
        .await
        .unwrap();
    assert!(a.auto_terminate_after_callback);
    assert!(a.spawn_callback_id.is_none());

    let reread = db::get_agent(&pool, &a.id).await.unwrap().unwrap();
    assert!(reread.auto_terminate_after_callback);
}

#[tokio::test]
async fn set_spawn_callback_id_round_trips() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let child = db::create_agent(&pool, "child", None, None, None, None, None, None, true)
        .await
        .unwrap();
    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();

    let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
    assert_eq!(reread.spawn_callback_id.as_deref(), Some(cb.id.as_str()));
}

#[tokio::test]
async fn lifecycle_terminate_emits_agent_terminated_with_reason() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "doomed", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(32);
    let ws = WorkspaceConfig::default();

    let outcome = saturn::lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &agent.id,
        "ephemeral_completed",
    )
    .await
    .unwrap();
    assert!(outcome.transitioned);
    assert_eq!(outcome.obligations_failed, 0);

    let reread = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Terminated);

    let mut saw_terminated = false;
    while let Ok(ev) = rx.try_recv() {
        if let SystemEvent::AgentTerminated { id, reason } = ev {
            if id == agent.id && reason == "ephemeral_completed" {
                saw_terminated = true;
            }
        }
    }
    assert!(saw_terminated, "expected AgentTerminated SSE event");
}

#[tokio::test]
async fn lifecycle_terminate_is_idempotent() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "once", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let (tx, _rx) = broadcast::channel::<SystemEvent>(8);
    let ws = WorkspaceConfig::default();

    let first = saturn::lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &agent.id,
        "forced",
    )
    .await
    .unwrap();
    assert!(first.transitioned);

    let second = saturn::lifecycle::terminate(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &agent.id,
        "forced",
    )
    .await
    .unwrap();
    assert!(!second.transitioned);
}

#[tokio::test]
async fn maybe_auto_terminate_fires_on_matching_spawn_callback() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let child = db::create_agent(&pool, "child", None, None, None, None, None, None, true)
        .await
        .unwrap();
    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();

    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();

    let fired = saturn::lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &child.id,
        &cb.id,
    )
    .await
    .unwrap();
    assert!(fired);

    let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn maybe_auto_terminate_is_a_clean_cut() {
    // End-to-end regression for the user-facing bug: an ephemeral agent
    // fulfilling its spawn callback must be a clean lifecycle exit, not an
    // "interruption." Specifically:
    //   (a) the watch channel is signaled with `Terminated` so the executor
    //       halts the in-flight turn (without it, the executor keeps running
    //       through queued tool calls — orphan-spawn risk);
    //   (b) `Terminated.history_framing()` is `None`, so the executor's
    //       interrupt-check sites skip writing a "[Turn ..." entry into
    //       history. The user sees no tombstone line in chat for what was a
    //       clean completion;
    //   (c) `AgentStatusChanged: terminated` fires before `AgentTerminated`,
    //       so persistent-agent UIs flip off "executing" instead of sticking.
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let child = db::create_agent(&pool, "child", None, None, None, None, None, None, true)
        .await
        .unwrap();
    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();
    db::transition_agent_status(&pool, &child.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(32);
    let ws = WorkspaceConfig::default();
    let imap = crate::common::empty_interrupt_map();
    let (interrupt_tx, mut interrupt_rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(child.id.clone(), interrupt_tx);

    let fired = saturn::lifecycle::maybe_auto_terminate_after_callback(
        &pool, &events_tx, &ws, &imap, &child.id, &cb.id,
    )
    .await
    .unwrap();
    assert!(fired);

    // (a) — interrupt channel signaled with Terminated.
    let cause = *interrupt_rx.borrow_and_update();
    assert_eq!(cause, Some(InterruptCause::Terminated));

    // (b) — the cause's framing is None; the executor would NOT write a
    // history entry. We assert the structural contract here rather than
    // running a full executor task in-test.
    assert_eq!(cause.unwrap().history_framing(), None);

    // (c) — event order: status_changed{terminated} before terminated; also
    // verify NO AgentInterrupted SSE fires (clean cut = no interrupted badge).
    let mut saw_status_terminated = false;
    let mut saw_agent_terminated = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            SystemEvent::AgentStatusChanged { id, status } if id == child.id => {
                assert_eq!(status, "terminated");
                assert!(
                    !saw_agent_terminated,
                    "status_changed must arrive before terminated"
                );
                saw_status_terminated = true;
            }
            SystemEvent::AgentTerminated { id, reason } if id == child.id => {
                assert_eq!(reason, "ephemeral_completed");
                assert!(
                    saw_status_terminated,
                    "terminated must arrive after status_changed"
                );
                saw_agent_terminated = true;
            }
            SystemEvent::AgentInterrupted { id, .. } if id == child.id => {
                panic!(
                    "AgentInterrupted must NOT fire for terminations — \
                     the executor's interrupt-check sites should short-circuit \
                     on `Terminated.history_framing() == None`"
                );
            }
            _ => {}
        }
    }
    assert!(
        saw_status_terminated,
        "missing AgentStatusChanged: terminated"
    );
    assert!(saw_agent_terminated, "missing AgentTerminated");
}

#[tokio::test]
async fn maybe_auto_terminate_noop_on_unrelated_callback() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let child = db::create_agent(&pool, "child", None, None, None, None, None, None, true)
        .await
        .unwrap();
    let stranger = db::create_agent(&pool, "stranger", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let spawn_cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &spawn_cb.id)
        .await
        .unwrap();

    let unrelated_cb = create_test_callback(&pool, &stranger.id, Some(&child.id), 60).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    let ws = WorkspaceConfig::default();

    let fired = saturn::lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &child.id,
        &unrelated_cb.id,
    )
    .await
    .unwrap();
    assert!(!fired);

    let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Idle);
}

#[tokio::test]
async fn maybe_auto_terminate_noop_when_flag_unset() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let child = db::create_agent(
        &pool,
        "persistent",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    // Even with spawn_callback_id pinned, flag=false means no termination.
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();

    let (tx, _rx) = broadcast::channel::<SystemEvent>(8);
    let ws = WorkspaceConfig::default();

    let fired = saturn::lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &child.id,
        &cb.id,
    )
    .await
    .unwrap();
    assert!(!fired);

    let reread = db::get_agent(&pool, &child.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Idle);
}
