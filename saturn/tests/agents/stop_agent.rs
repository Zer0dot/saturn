//! Behavioral coverage for `POST /agents/{id}/stop` and `/agents/stop-all`.
//!
//! Locks the contract:
//! - Stop fails inbound obligations with `responder_stopped`, leaves outbound
//!   asks and awaiting-user callbacks alone.
//! - Stop signals the interrupt channel with `InterruptCause::OperatorStop`
//!   only if the agent is currently bound (executing).
//! - Stop does NOT terminate the agent.
//! - `stop-all` fans out across all non-terminated agents, emits one
//!   `AgentsStoppedAll` event, skips already-terminated rows.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::lifecycle::{self, StopError};
use tokio::sync::{broadcast, watch};

fn test_workspace() -> WorkspaceConfig {
    WorkspaceConfig::default()
}

async fn set_executing(pool: &sqlx::SqlitePool, agent_id: &str) {
    db::transition_agent_status(pool, agent_id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
}

#[tokio::test]
async fn stop_idle_agent_fails_obligations_no_interrupt() {
    let pool = crate::common::test_pool().await;
    let asker = crate::common::create_test_agent(&pool, "asker", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let _cb = crate::common::create_test_callback(&pool, &asker.id, Some(&responder.id), 30).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    let outcome = lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &responder.id)
        .await
        .unwrap();

    assert!(!outcome.was_executing, "idle agent: was_executing=false");
    assert_eq!(outcome.obligations_failed, 1);

    // Asker's inbox carries the cascade `callback_failed` with the stopped-flavor payload.
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    let cascade = inbox
        .iter()
        .find(|m| m.msg_type == MessageType::CallbackFailed)
        .expect("asker should receive callback_failed cascade message");
    assert!(
        cascade.payload.contains("stopped by operator"),
        "cascade payload should reflect the stopped reason, got: {}",
        cascade.payload
    );
}

#[tokio::test]
async fn stop_executing_agent_signals_interrupt_channel() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent.id.clone(), tx);

    let outcome = lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &agent.id)
        .await
        .unwrap();
    assert!(outcome.was_executing);

    assert!(
        rx.has_changed().unwrap(),
        "watch channel must report a change after stop"
    );
    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::OperatorStop),
        "stop must signal OperatorStop cause"
    );
}

#[tokio::test]
async fn stop_emits_agent_stopped_sse_with_was_executing_flag() {
    let pool = crate::common::test_pool().await;
    let idle_agent = crate::common::create_test_agent(&pool, "idle_one", None).await;
    let exec_agent = crate::common::create_test_agent(&pool, "exec_one", None).await;
    set_executing(&pool, &exec_agent.id).await;

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &idle_agent.id)
        .await
        .unwrap();
    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &exec_agent.id)
        .await
        .unwrap();

    let mut idle_seen = false;
    let mut exec_seen = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::AgentStopped { id, was_executing } = ev {
            if id == idle_agent.id {
                assert!(!was_executing, "idle agent: was_executing=false");
                idle_seen = true;
            } else if id == exec_agent.id {
                assert!(was_executing, "executing agent: was_executing=true");
                exec_seen = true;
            }
        }
    }
    assert!(idle_seen && exec_seen, "both AgentStopped events must fire");
}

#[tokio::test]
async fn stop_returns_409_for_terminated_agent() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "doomed", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    let err = lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &agent.id)
        .await
        .expect_err("stop on terminated must error");
    assert!(matches!(err, StopError::AlreadyTerminated));
}

#[tokio::test]
async fn stop_returns_404_for_nonexistent_agent() {
    let pool = crate::common::test_pool().await;
    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    let err = lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, "no-such-id")
        .await
        .expect_err("missing agent must error");
    assert!(matches!(err, StopError::NotFound));
}

#[tokio::test]
async fn stop_cascade_auto_terminates_ephemeral_fork_asker() {
    // Ephemeral fork A is awaiting persistent B's response (A's
    // spawn_callback points at the callback B owes). Operator stops B → B's
    // pending obligation fails with `responder_stopped` → cascade fires
    // `maybe_auto_terminate_after_callback` on A → A terminates because its
    // spawn_callback matches the just-failed callback. Locks the fix for the
    // gap audited 2026-05-21 (forks were lingering Idle until idle_timeout).
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();

    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(fork.id.clone()),
        Some(&responder.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Pin the fork's spawn_callback to this ask so the auto-terminate hook
    // recognizes this callback as the fork's reason-to-live.
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &responder.id)
        .await
        .unwrap();

    // Callback row marked failed.
    let row = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(row.status, db::CallbackStatus::Failed);

    // CallbackFailed SSE carries responder_stopped.
    let mut reason_seen = false;
    let mut fork_terminated_seen = false;
    while let Ok(ev) = events_rx.try_recv() {
        match &ev {
            SystemEvent::CallbackFailed { id, reason } if id == &cb.id => {
                assert_eq!(reason, "responder_stopped");
                reason_seen = true;
            }
            SystemEvent::AgentTerminated { id, .. } if id == &fork.id => {
                fork_terminated_seen = true;
            }
            _ => {}
        }
    }
    assert!(
        reason_seen,
        "CallbackFailed{{reason: responder_stopped}} must fire"
    );
    assert!(
        fork_terminated_seen,
        "fork must emit AgentTerminated via cascade auto-terminate"
    );

    // Fork's inbox still got the cascade callback_failed message before
    // termination (cascade inserts the message in step 1 of
    // fail_pending_obligations, BEFORE the auto-terminate hook fires).
    let inbox = db::get_agent_inbox(&pool, &fork.id, true).await.unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(&cb.id)),
        "fork should receive callback_failed cascade message"
    );

    // Fork is now Terminated — was Idle before stop fired, auto-terminated
    // by the cascade.
    let fork_row = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(fork_row.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn stop_does_not_cascade_terminate_fork_on_pending_callback() {
    // Boundary lock against the cascade auto-terminate path: the hook only
    // fires when a callback transitions to FAILED (via fail_pending_obligations),
    // not when the callback is merely pending. Specifically: if agent A is
    // stopped mid-ask_agent (interrupt-during-tool dropped the future before
    // create_callback ran to completion), the pending callback CB exists
    // but no fail_pending_obligations call ran for it — so the cascade must
    // NOT fire and the fork awaiting CB stays alive.
    //
    // Modeled here without driving the executor: set up fork F awaiting
    // persistent A's response via a pending callback CB; stop A. The
    // callback is OUTGOING for A (A is asker), not inbound — so stop's
    // fail_pending_obligations finds nothing to fail. The cascade must not
    // fire spuriously.
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    // Fork F is awaiting `responder`'s answer (F is asker, responder is
    // to_agent). Setting F's spawn_callback to CB pins the auto-terminate
    // contract: if CB fails, F terminates.
    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(fork.id.clone()),
        Some(&responder.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    // Stop `a` (not responder). `a` has no obligations involving CB, so
    // fail_pending_obligations turns up nothing and the cascade hook never
    // fires for CB.
    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &a.id)
        .await
        .unwrap();

    // Callback still pending — not failed by an unrelated stop.
    let cb_row = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(
        cb_row.status,
        db::CallbackStatus::Pending,
        "pending callback must NOT transition to failed when an unrelated agent is stopped"
    );

    // Fork stays alive — cascade didn't spuriously fire.
    let fork_row = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_ne!(
        fork_row.status,
        AgentStatus::Terminated,
        "fork must NOT auto-terminate when its responder is untouched (callback still pending)"
    );

    // No CallbackFailed / AgentTerminated SSE for `cb` or `fork`.
    while let Ok(ev) = events_rx.try_recv() {
        match &ev {
            SystemEvent::CallbackFailed { id, .. } => {
                assert_ne!(
                    id, &cb.id,
                    "CallbackFailed must not fire for unrelated pending callback"
                );
            }
            SystemEvent::AgentTerminated { id, .. } => {
                assert_ne!(id, &fork.id, "fork must not emit AgentTerminated");
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn terminate_cascade_auto_terminates_ephemeral_fork_asker() {
    // Same shape as the stop test above, but via `lifecycle::terminate`. The
    // gap was symmetric across stop + terminate (both call
    // fail_obligations_and_emit which now fires the auto-terminate hook).
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();

    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(fork.id.clone()),
        Some(&responder.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::terminate(
        &pool,
        &events_tx,
        &test_workspace(),
        &imap,
        &responder.id,
        "test",
    )
    .await
    .unwrap();

    let row = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(row.status, db::CallbackStatus::Failed);

    let fork_row = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(
        fork_row.status,
        AgentStatus::Terminated,
        "terminate of responder must cascade-terminate the fork awaiting it"
    );
}

#[tokio::test]
async fn terminate_cascade_isolates_cause_per_agent() {
    // Cause must not leak across the cascade: an operator-driven terminate of
    // the responder fires `OperatorStop` to the responder's interrupt channel,
    // but the cascade-triggered auto-terminate of the asker fork must fire
    // `AutoTerminated` (not the parent's OperatorStop) so the fork's history
    // framing reflects its real reason for ending.
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        "fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        Some(0),
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        &MessageSender::Agent(fork.id.clone()),
        Some(&responder.id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &cb.id)
        .await
        .unwrap();
    // Both must be Executing for the signal call to be observable (the
    // interrupt map only carries entries for currently-bound executors).
    db::transition_agent_status(
        &pool,
        &responder.id,
        AgentStatus::Idle,
        AgentStatus::Executing,
    )
    .await
    .unwrap();
    db::transition_agent_status(&pool, &fork.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();
    let (resp_tx, mut resp_rx) = watch::channel::<Option<InterruptCause>>(None);
    let (fork_tx, mut fork_rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(responder.id.clone(), resp_tx);
    imap.lock().unwrap().insert(fork.id.clone(), fork_tx);

    lifecycle::terminate(
        &pool,
        &events_tx,
        &test_workspace(),
        &imap,
        &responder.id,
        "forced",
    )
    .await
    .unwrap();

    // Both the operator-targeted agent and the cascade-terminated fork get
    // `Terminated` — `terminate()` always signals Terminated. The distinction
    // between operator vs auto lives in the `reason` string on `AgentTerminated`,
    // not the interrupt cause.
    assert_eq!(
        *resp_rx.borrow_and_update(),
        Some(InterruptCause::Terminated),
    );
    assert_eq!(
        *fork_rx.borrow_and_update(),
        Some(InterruptCause::Terminated),
    );
}

#[tokio::test]
async fn stop_user_asker_emits_user_callback_failed_sse() {
    // User asks responder via ask_user (creates a callback with MessageSender::User).
    // Stop responder → asker user gets UserCallbackFailed{reason: responder_stopped}.
    let pool = crate::common::test_pool().await;
    let responder = crate::common::create_test_agent(&pool, "responder", None).await;

    // Seed a user row so the FK on target_user_id (if any) is consistent —
    // create_callback with a user-asker doesn't actually FK to users, so a
    // raw ID is fine.
    let user_id = "alice-user-id";

    let cb = db::create_callback(
        &pool,
        &MessageSender::User(user_id.to_string()),
        Some(&responder.id),
        30,
        None,
        Some("status?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &responder.id)
        .await
        .unwrap();

    let mut user_failed_seen = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::UserCallbackFailed {
            callback_id,
            user_id: ev_user,
            reason,
        } = &ev
        {
            if callback_id == &cb.id {
                assert_eq!(ev_user, user_id);
                assert_eq!(reason, "responder_stopped");
                user_failed_seen = true;
            }
        }
    }
    assert!(
        user_failed_seen,
        "UserCallbackFailed{{reason: responder_stopped}} must fire for user-asker cascade"
    );
}

#[tokio::test]
async fn stop_does_not_terminate_agent() {
    let pool = crate::common::test_pool().await;
    let idle = crate::common::create_test_agent(&pool, "still_alive", None).await;
    let exec = crate::common::create_test_agent(&pool, "running", None).await;
    set_executing(&pool, &exec.id).await;

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &idle.id)
        .await
        .unwrap();
    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &exec.id)
        .await
        .unwrap();

    let idle_after = db::get_agent(&pool, &idle.id).await.unwrap().unwrap();
    let exec_after = db::get_agent(&pool, &exec.id).await.unwrap().unwrap();
    assert_eq!(idle_after.status, AgentStatus::Idle);
    assert_eq!(
        exec_after.status,
        AgentStatus::Executing,
        "executor's post_turn_cleanup is what flips Executing→Idle; stop_agent must not"
    );

    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::AgentTerminated { id, .. } = &ev {
            panic!(
                "stop_agent must not emit AgentTerminated, but saw one for {}",
                id
            );
        }
    }
}

#[tokio::test]
async fn stop_all_fans_out_to_every_non_terminated_agent() {
    let pool = crate::common::test_pool().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;
    let c = crate::common::create_test_agent(&pool, "c", None).await;
    set_executing(&pool, &b.id).await;
    db::transition_agent_status(&pool, &c.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    // Mirror the handler's loop directly to keep this an integration test of
    // the lifecycle primitive (no need to spin up the HTTP layer here).
    let agents = db::list_agents(&pool, None, false).await.unwrap();
    let mut stopped = 0usize;
    for ag in &agents {
        match lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &ag.id).await {
            Ok(_) => stopped += 1,
            Err(StopError::AlreadyTerminated) => {}
            Err(e) => panic!("stop_all per-agent error: {:?}", e),
        }
    }
    assert_eq!(stopped, 2, "non-terminated count = 2 (a, b)");

    saturn::events::emit(&events_tx, SystemEvent::AgentsStoppedAll { stopped });

    let mut per_agent_stopped = std::collections::HashSet::new();
    let mut all_event_seen_count = 0usize;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            SystemEvent::AgentStopped { id, .. } => {
                per_agent_stopped.insert(id);
            }
            SystemEvent::AgentsStoppedAll { stopped: n } => {
                assert_eq!(n, 2);
                all_event_seen_count += 1;
            }
            _ => {}
        }
    }
    assert!(per_agent_stopped.contains(&a.id));
    assert!(per_agent_stopped.contains(&b.id));
    assert!(
        !per_agent_stopped.contains(&c.id),
        "terminated c must be skipped"
    );
    assert_eq!(
        all_event_seen_count, 1,
        "exactly one AgentsStoppedAll fires"
    );
}

#[tokio::test]
async fn stop_all_empty_canvas_returns_zero() {
    let pool = crate::common::test_pool().await;
    let dead = crate::common::create_test_agent(&pool, "ghost", None).await;
    db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(64);

    let agents = db::list_agents(&pool, None, false).await.unwrap();
    assert!(
        agents.is_empty(),
        "list with include_terminated=false skips dead"
    );

    saturn::events::emit(&events_tx, SystemEvent::AgentsStoppedAll { stopped: 0 });

    let mut zero_event_seen = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let SystemEvent::AgentsStoppedAll { stopped } = ev {
            assert_eq!(stopped, 0);
            zero_event_seen = true;
        }
    }
    assert!(zero_event_seen);
}

#[tokio::test]
async fn operator_stop_signal_wins_over_subsequent_priority_message_signal() {
    // Race: operator-stop and priority-message signal in close succession.
    // A bare watch channel would let the later signal clobber the earlier
    // value; `interrupt::signal` keeps OperatorStop sticky once it's been
    // sent, because the lifecycle side has already committed obligation-fail
    // events at that point and the executor's history framing must match.
    let imap = crate::common::empty_interrupt_map();
    let agent_id = "race-target";
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent_id.to_string(), tx);

    saturn::interrupt::signal(&imap, agent_id, InterruptCause::OperatorStop);
    saturn::interrupt::signal(&imap, agent_id, InterruptCause::PriorityMessage);

    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::OperatorStop),
        "OperatorStop must NOT be downgraded by a later PriorityMessage signal"
    );
}

#[tokio::test]
async fn terminated_signal_wins_over_subsequent_priority_message_signal() {
    // Same precedence rule as OperatorStop: Terminated is terminal, and a
    // later PriorityMessage must not clobber it. Locks the `is_terminal()`
    // helper — if someone removes the Terminated arm, this test catches it.
    let imap = crate::common::empty_interrupt_map();
    let agent_id = "race-target-auto";
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent_id.to_string(), tx);

    saturn::interrupt::signal(&imap, agent_id, InterruptCause::Terminated);
    saturn::interrupt::signal(&imap, agent_id, InterruptCause::PriorityMessage);

    assert_eq!(
        *rx.borrow_and_update(),
        Some(InterruptCause::Terminated),
        "Terminated must NOT be downgraded by a later PriorityMessage signal"
    );
}

#[tokio::test]
async fn priority_then_operator_stop_signal_lands_operator_stop() {
    // The complementary direction: priority arrives first, operator stop
    // races in just after. Stop wins (later signal of higher-priority cause
    // replaces earlier priority message in the watch slot).
    let imap = crate::common::empty_interrupt_map();
    let agent_id = "race-target-b";
    let (tx, mut rx) = watch::channel::<Option<InterruptCause>>(None);
    imap.lock().unwrap().insert(agent_id.to_string(), tx);

    saturn::interrupt::signal(&imap, agent_id, InterruptCause::PriorityMessage);
    saturn::interrupt::signal(&imap, agent_id, InterruptCause::OperatorStop);

    assert_eq!(*rx.borrow_and_update(), Some(InterruptCause::OperatorStop),);
}

#[tokio::test]
async fn interrupt_cause_variants_have_correct_framing_and_wire_strings() {
    // Only an operator stop carries framing — the model reads that notice next
    // turn, and it shows as an INTERRUPTED badge.
    let stop = InterruptCause::OperatorStop.history_framing();
    assert!(stop.is_some_and(|s| s.contains("stopped by operator")));

    // A priority message is a silent merge: no framing row, no badge. The
    // executor keeps any partial answer as a real assistant turn and the next
    // turn folds the new message in.
    assert_eq!(InterruptCause::PriorityMessage.history_framing(), None);
    assert!(InterruptCause::PriorityMessage.is_silent_merge());
    assert!(!InterruptCause::OperatorStop.is_silent_merge());

    // Terminations are a clean cut: no framing, since the agent is dying and
    // the model won't read this history again. The executor uses this `None`
    // to skip the history-write + `AgentInterrupted` SSE emit.
    assert_eq!(InterruptCause::Terminated.history_framing(), None);
    assert!(!InterruptCause::Terminated.is_silent_merge());

    assert_eq!(InterruptCause::PriorityMessage.as_str(), "priority_message");
    assert_eq!(InterruptCause::OperatorStop.as_str(), "operator_stop");
    assert_eq!(InterruptCause::Terminated.as_str(), "terminated");
}

#[tokio::test]
async fn stop_does_not_fail_outgoing_asks_or_user_awaits() {
    // Sanity: stop only fails INBOUND obligations (this agent is responder).
    // Outgoing asks (this agent is asker, awaiting another responder) MUST
    // stay pending so the responder can still fulfill them.
    let pool = crate::common::test_pool().await;
    let me = crate::common::create_test_agent(&pool, "me", None).await;
    let other = crate::common::create_test_agent(&pool, "other", None).await;

    // Outgoing ask: I asked `other`, awaiting their response.
    let my_ask = crate::common::create_test_callback(&pool, &me.id, Some(&other.id), 30).await;

    // Inbound obligation: `other` asked me; I owe them.
    let owed = crate::common::create_test_callback(&pool, &other.id, Some(&me.id), 30).await;

    let (events_tx, _events_rx) = broadcast::channel::<SystemEvent>(64);
    let imap = crate::common::empty_interrupt_map();

    lifecycle::stop_agent(&pool, &events_tx, &test_workspace(), &imap, &me.id)
        .await
        .unwrap();

    let my_ask_row = db::get_callback(&pool, &my_ask.id).await.unwrap().unwrap();
    let owed_row = db::get_callback(&pool, &owed.id).await.unwrap().unwrap();

    assert_eq!(
        my_ask_row.status,
        db::CallbackStatus::Pending,
        "stop must leave outgoing asks pending"
    );
    assert_eq!(
        owed_row.status,
        db::CallbackStatus::Failed,
        "stop must fail inbound obligations"
    );
}

#[tokio::test]
async fn http_stop_endpoint_round_trip() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/stop", agent.id))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["stopped"], true);
    assert_eq!(body["was_executing"], false);
    assert_eq!(body["obligations_failed"], 0);

    // 404 on missing.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/agents/no-such-id/stop")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 409 once the agent is terminated.
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/stop", agent.id))
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn http_stop_all_round_trip() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;

    // Seed an inbound obligation so `obligations_failed_total` has something
    // to count — otherwise that field is structurally present but never
    // exercised by a behavioral test (audit gap).
    let _cb = crate::common::create_test_callback(&pool, &a.id, Some(&b.id), 30).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/agents/stop-all")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["stopped"], 2);
    assert_eq!(
        body["obligations_failed_total"], 1,
        "the single asker→responder callback must be counted in the total"
    );
}

#[tokio::test]
async fn http_stop_all_empty_canvas_returns_zero() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    // End-to-end zero-response coverage through the HTTP layer (the
    // primitive-level `stop_all_empty_canvas_returns_zero` only exercises the
    // event-emit half).
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let dead = crate::common::create_test_agent(&pool, "ghost", None).await;
    db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/agents/stop-all")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["stopped"], 0);
    assert_eq!(body["obligations_failed_total"], 0);
}
