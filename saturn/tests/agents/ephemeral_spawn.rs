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

use crate::common::{create_test_agent, create_test_callback, test_pool};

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

// --- Spawn → callback-ping race regressions ------------------------------
//
// A spawned child must read its spawn task before any "unfulfilled callback"
// system reminder about that very obligation. Two layers guard this:
//   1. get_next_message ranks `callback_request` ahead of `system`.
//   2. spawn_agent writes the obligation + task message in one transaction,
//      so the child is never observable as obligated + empty-inboxed.

/// Precedence: a `callback_request` task outranks a `system` reminder even when
/// the reminder arrived first. Locks layer 1 independent of timing.
#[tokio::test]
async fn get_next_message_prefers_callback_request_over_system_reminder() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let child = create_test_agent(&pool, "child", None).await;

    // System reminder lands first, then the real spawn task.
    db::create_message(
        &pool,
        &db::MessageSender::System,
        &child.id,
        db::MessageType::System,
        None,
        "SYSTEM REMINDER: unfulfilled callbacks",
        None,
        None,
    )
    .await
    .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::Agent(parent.id.clone()),
        &child.id,
        db::MessageType::CallbackRequest,
        None,
        "review this PR",
        None,
        None,
    )
    .await
    .unwrap();

    let next = db::get_next_message(&pool, &child.id, None)
        .await
        .unwrap()
        .expect("a message is queued");
    assert_eq!(next.msg_type, db::MessageType::CallbackRequest);
    assert_eq!(next.payload, "review this PR");
}

/// A `callback_request` is a guaranteed-delivery obligation: it outranks a
/// `system` reminder and bypasses the workstream filter (like callback
/// response/failed), so a workstreamed child still reads its task first.
#[tokio::test]
async fn callback_request_outranks_system_even_across_workstreams() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let child = create_test_agent(&pool, "child", None).await;

    db::create_message(
        &pool,
        &db::MessageSender::System,
        &child.id,
        db::MessageType::System,
        None,
        "reminder",
        None,
        None,
    )
    .await
    .unwrap();
    // Task tagged with the parent's workstream; child queried under a different one.
    db::create_message(
        &pool,
        &db::MessageSender::Agent(parent.id.clone()),
        &child.id,
        db::MessageType::CallbackRequest,
        Some("ws-parent"),
        "task",
        None,
        None,
    )
    .await
    .unwrap();

    let next = db::get_next_message(&pool, &child.id, Some("ws-child"))
        .await
        .unwrap()
        .expect("the obligation is delivered despite the workstream mismatch");
    assert_eq!(next.msg_type, db::MessageType::CallbackRequest);
}

/// Documents the race the atomic spawn write closes: an obligation with an
/// empty inbox is exactly the "zombie" state the dispatcher pings. The task
/// message must accompany the obligation to suppress the premature ping.
#[tokio::test]
async fn obligation_without_task_message_is_the_ping_window() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let child = db::create_agent(
        &pool,
        "child",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        true,
    )
    .await
    .unwrap();

    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();

    // Obligation + empty inbox → the zombie short-circuit fires.
    let needing = db::list_agents_needing_callback_ping(&pool, 1)
        .await
        .unwrap();
    assert!(
        needing.iter().any(|a| a.id == child.id),
        "an obligation with an empty inbox is pingable — this is the window"
    );

    // Writing the task message closes the window.
    db::create_message(
        &pool,
        &db::MessageSender::Agent(parent.id.clone()),
        &child.id,
        db::MessageType::CallbackRequest,
        None,
        "task",
        Some(&cb.id),
        None,
    )
    .await
    .unwrap();
    let needing = db::list_agents_needing_callback_ping(&pool, 1)
        .await
        .unwrap();
    assert!(
        !needing.iter().any(|a| a.id == child.id),
        "the unread task message must suppress the ping"
    );
}

/// Reproduces the full kill chain end-to-end and proves the atomic spawn write
/// closes it. A child left in the pre-fix window (obligation pinned, inbox
/// empty) is ping-eligible; when it "answers" that ping by fulfilling its spawn
/// callback, auto-terminate fires and the task would die unread. Shipping the
/// task message alongside the obligation keeps the child out of that window.
#[tokio::test]
async fn premature_ping_kill_chain_is_closed_by_atomic_spawn_write() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;

    // (1) Broken state: obligation pinned, NO task message — the race window.
    let windowed = db::create_agent(
        &pool,
        "windowed",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        true,
    )
    .await
    .unwrap();
    let cb_w = create_test_callback(&pool, &parent.id, Some(&windowed.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &windowed.id, &cb_w.id)
        .await
        .unwrap();

    // The dispatcher would ping it (idle + obligation + empty inbox)...
    let needing = db::list_agents_needing_callback_ping(&pool, 1)
        .await
        .unwrap();
    assert!(needing.iter().any(|a| a.id == windowed.id));

    // ...and answering that ping by fulfilling the spawn callback auto-terminates
    // the child — the bug.
    let (tx, _rx) = broadcast::channel::<SystemEvent>(8);
    let ws = WorkspaceConfig::default();
    let fired = saturn::lifecycle::maybe_auto_terminate_after_callback(
        &pool,
        &tx,
        &ws,
        &crate::common::empty_interrupt_map(),
        &windowed.id,
        &cb_w.id,
    )
    .await
    .unwrap();
    assert!(
        fired,
        "premature fulfill auto-terminates the windowed child"
    );
    let reread = db::get_agent(&pool, &windowed.id).await.unwrap().unwrap();
    assert_eq!(reread.status, AgentStatus::Terminated);

    // (2) Fixed state: the atomic write ships the task with the obligation, so
    // the child is never ping-eligible and never reaches that fulfill path.
    let safe = db::create_agent(
        &pool,
        "safe",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        true,
    )
    .await
    .unwrap();
    let cb_s = create_test_callback(&pool, &parent.id, Some(&safe.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &safe.id, &cb_s.id)
        .await
        .unwrap();
    db::create_message(
        &pool,
        &db::MessageSender::Agent(parent.id.clone()),
        &safe.id,
        db::MessageType::CallbackRequest,
        None,
        "review this PR",
        Some(&cb_s.id),
        None,
    )
    .await
    .unwrap();

    let needing = db::list_agents_needing_callback_ping(&pool, 1)
        .await
        .unwrap();
    assert!(
        !needing.iter().any(|a| a.id == safe.id),
        "atomic write keeps the child out of the ping window"
    );
    let reread = db::get_agent(&pool, &safe.id).await.unwrap().unwrap();
    assert_ne!(reread.status, AgentStatus::Terminated);
}
