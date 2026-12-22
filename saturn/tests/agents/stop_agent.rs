//! Behavioral coverage for `POST /agents/{id}/stop` and `/agents/stop-all`.
//!
//! - Stop fails inbound obligations (`responder_stopped`); outbound/user asks untouched.
//! - Stop signals `InterruptCause::OperatorStop` only if the agent is executing.
//! - Stop does NOT terminate the agent.
//! - `stop-all` fans out across non-terminated agents, emits one `AgentsStoppedAll`.

use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::lifecycle::{self, StopError, StopOutcome};
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, create_test_callback, drain,
    empty_interrupt_map, test_app_with_events, test_pool, Api,
};
use crate::support::{set_status, watch_agent};

async fn stop(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    imap: &saturn::InterruptMap,
    agent_id: &str,
) -> Result<StopOutcome, StopError> {
    lifecycle::stop_agent(pool, events, &Default::default(), imap, agent_id).await
}

/// A fork of `parent` waiting on `responder`; its spawn callback is that ask,
/// so failing the ask ends the fork.
async fn fork_awaiting(
    pool: &SqlitePool,
    parent: &db::Agent,
    responder: &db::Agent,
) -> (db::Agent, db::Callback) {
    let fork = db::create_ephemeral_agent(
        pool,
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
    let cb = create_test_callback(pool, &fork.id, Some(&responder.id), 30).await;
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork, cb)
}

#[tokio::test]
async fn stop_fails_only_inbound_obligations_and_wakes_the_asker() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let owed = create_test_callback(&pool, &asker.id, Some(&responder.id), 30).await;
    let outgoing = create_test_callback(&pool, &responder.id, Some(&asker.id), 30).await;
    let (events, _rx) = broadcast::channel::<SystemEvent>(64);
    let imap = empty_interrupt_map();
    let mut asker_rx = watch_agent(&imap, &asker.id);

    let outcome = stop(&pool, &events, &imap, &responder.id).await.unwrap();

    assert!(!outcome.was_executing, "idle agent: was_executing=false");
    assert_eq!(outcome.obligations_failed, 1);
    assert_eq!(
        callback_row(&pool, &owed.id).await.status,
        CallbackStatus::Failed,
        "stop must fail inbound obligations"
    );
    assert_eq!(
        callback_row(&pool, &outgoing.id).await.status,
        CallbackStatus::Pending,
        "stop must leave outgoing asks pending"
    );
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
    assert!(
        asker_rx.has_changed().unwrap(),
        "asker channel must be signaled when its obligation fails on stop"
    );
    assert_eq!(
        *asker_rx.borrow_and_update(),
        Some(InterruptCause::PriorityMessage),
        "failure notice must wake the asker as a priority merge"
    );
}

#[tokio::test]
async fn stop_interrupts_only_an_executing_agent_and_never_terminates() {
    for status in [AgentStatus::Idle, AgentStatus::Executing] {
        let executing = status == AgentStatus::Executing;
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "victim", None).await;
        if executing {
            set_status(&pool, &agent.id, AgentStatus::Executing).await;
        }
        let (events, mut events_rx) = broadcast::channel::<SystemEvent>(64);
        let imap = empty_interrupt_map();
        let mut rx = watch_agent(&imap, &agent.id);

        let outcome = stop(&pool, &events, &imap, &agent.id).await.unwrap();

        assert_eq!(outcome.was_executing, executing, "{status:?}");
        assert_eq!(rx.has_changed().unwrap(), executing, "{status:?}");
        if executing {
            assert_eq!(
                *rx.borrow_and_update(),
                Some(InterruptCause::OperatorStop),
                "stop must signal OperatorStop cause"
            );
        }
        assert_eq!(
            agent_row(&pool, &agent.id).await.status,
            status,
            "executor's post_turn_cleanup is what flips Executing→Idle; stop_agent must not"
        );
        let events = drain(&mut events_rx);
        let flags: Vec<bool> = events
            .iter()
            .filter_map(|ev| match ev {
                SystemEvent::AgentStopped { id, was_executing } if *id == agent.id => {
                    Some(*was_executing)
                }
                _ => None,
            })
            .collect();
        assert!(!flags.is_empty(), "{status:?}: AgentStopped must fire");
        assert!(flags.iter().all(|f| *f == executing), "{status:?}");
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, SystemEvent::AgentTerminated { .. })),
            "stop_agent must not emit AgentTerminated"
        );
    }
}

#[tokio::test]
async fn stop_errors_for_terminated_and_missing_agents() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "doomed", None).await;
    set_status(&pool, &agent.id, AgentStatus::Terminated).await;
    let (events, _rx) = broadcast::channel::<SystemEvent>(64);
    let imap = empty_interrupt_map();

    let err = stop(&pool, &events, &imap, &agent.id)
        .await
        .expect_err("stop on terminated must error");
    assert!(matches!(err, StopError::AlreadyTerminated));
    let err = stop(&pool, &events, &imap, "no-such-id")
        .await
        .expect_err("missing agent must error");
    assert!(matches!(err, StopError::NotFound));
}

/// Stopping the responder fails the fork's spawn callback and so
/// cascade-terminates the fork (else it lingers idle).
#[tokio::test]
async fn stop_cascade_auto_terminates_ephemeral_fork_asker() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let (fork, cb) = fork_awaiting(&pool, &parent, &responder).await;
    let (events, mut events_rx) = broadcast::channel::<SystemEvent>(64);

    stop(&pool, &events, &empty_interrupt_map(), &responder.id)
        .await
        .unwrap();

    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        CallbackStatus::Failed
    );
    let events = drain(&mut events_rx);
    let reasons: Vec<&String> = events
        .iter()
        .filter_map(|ev| match ev {
            SystemEvent::CallbackFailed { id, reason } if *id == cb.id => Some(reason),
            _ => None,
        })
        .collect();
    assert!(
        !reasons.is_empty(),
        "CallbackFailed{{reason: responder_stopped}} must fire"
    );
    assert!(reasons.iter().all(|r| *r == "responder_stopped"));
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, SystemEvent::AgentTerminated { id, .. } if *id == fork.id)),
        "fork must emit AgentTerminated via cascade auto-terminate"
    );
    // Cascade delivers callback_failed before auto-terminate fires.
    let inbox = db::get_agent_inbox(&pool, &fork.id, true).await.unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(&cb.id)),
        "fork should receive callback_failed cascade message"
    );
    assert_eq!(
        agent_row(&pool, &fork.id).await.status,
        AgentStatus::Terminated
    );
}

/// Auto-terminate fires only on FAILED callbacks: stopping an unrelated agent
/// must not fail or cascade-terminate a fork whose ask is still pending.
#[tokio::test]
async fn stop_does_not_cascade_terminate_fork_on_pending_callback() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let a = create_test_agent(&pool, "a", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let (fork, cb) = fork_awaiting(&pool, &parent, &responder).await;
    let (events, mut events_rx) = broadcast::channel::<SystemEvent>(64);

    stop(&pool, &events, &empty_interrupt_map(), &a.id)
        .await
        .unwrap();

    assert_eq!(
        callback_row(&pool, &cb.id).await.status,
        CallbackStatus::Pending,
        "pending callback must NOT transition to failed when an unrelated agent is stopped"
    );
    assert_ne!(
        agent_row(&pool, &fork.id).await.status,
        AgentStatus::Terminated,
        "fork must NOT auto-terminate when its responder is untouched (callback still pending)"
    );
    for ev in drain(&mut events_rx) {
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

/// Terminating the responder cascade-terminates the fork awaiting it, idle or
/// executing. Both get `Terminated`; operator-vs-auto lives in
/// `AgentTerminated.reason`, so the cause never leaks across the cascade.
#[tokio::test]
async fn terminate_cascade_terminates_the_fork_asker_with_its_own_cause() {
    for status in [AgentStatus::Idle, AgentStatus::Executing] {
        let executing = status == AgentStatus::Executing;
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "parent", None).await;
        let responder = create_test_agent(&pool, "responder", None).await;
        let (fork, cb) = fork_awaiting(&pool, &parent, &responder).await;
        let (events, _rx) = broadcast::channel::<SystemEvent>(64);
        let imap = empty_interrupt_map();
        // The interrupt map only carries bound (Executing) executors.
        let watches = if executing {
            set_status(&pool, &responder.id, AgentStatus::Executing).await;
            set_status(&pool, &fork.id, AgentStatus::Executing).await;
            Some((
                watch_agent(&imap, &responder.id),
                watch_agent(&imap, &fork.id),
            ))
        } else {
            None
        };

        lifecycle::terminate(
            &pool,
            &events,
            &Default::default(),
            &imap,
            &responder.id,
            "forced",
        )
        .await
        .unwrap();

        assert_eq!(
            callback_row(&pool, &cb.id).await.status,
            CallbackStatus::Failed,
            "{status:?}"
        );
        assert_eq!(
            agent_row(&pool, &fork.id).await.status,
            AgentStatus::Terminated,
            "{status:?}: terminate of responder must cascade-terminate the fork awaiting it"
        );
        if let Some((mut resp_rx, mut fork_rx)) = watches {
            assert_eq!(
                *resp_rx.borrow_and_update(),
                Some(InterruptCause::Terminated)
            );
            assert_eq!(
                *fork_rx.borrow_and_update(),
                Some(InterruptCause::Terminated)
            );
        }
    }
}

/// A user asker has no inbox: stop emits `UserCallbackFailed` instead.
#[tokio::test]
async fn stop_user_asker_emits_user_callback_failed_sse() {
    let pool = test_pool().await;
    let responder = create_test_agent(&pool, "responder", None).await;
    // create_callback with a user-asker doesn't FK to users; a raw ID is fine.
    let user_id = "alice-user-id";
    let user = MessageSender::User(user_id.to_string());
    let cb = ask_callback(&pool, &user, Some(&responder.id), 30, "status?").await;
    let (events, mut events_rx) = broadcast::channel::<SystemEvent>(64);

    stop(&pool, &events, &empty_interrupt_map(), &responder.id)
        .await
        .unwrap();

    let failed: Vec<(String, String)> = drain(&mut events_rx)
        .into_iter()
        .filter_map(|ev| match ev {
            SystemEvent::UserCallbackFailed {
                callback_id,
                user_id,
                reason,
            } if callback_id == cb.id => Some((user_id, reason)),
            _ => None,
        })
        .collect();
    assert!(
        !failed.is_empty(),
        "UserCallbackFailed{{reason: responder_stopped}} must fire for user-asker cascade"
    );
    for (ev_user, reason) in failed {
        assert_eq!(ev_user, user_id);
        assert_eq!(reason, "responder_stopped");
    }
}

/// `interrupt::signal` keeps terminal causes sticky: a bare watch channel would
/// let a later PriorityMessage clobber them.
#[test]
fn terminal_interrupt_causes_are_never_downgraded() {
    use InterruptCause::{OperatorStop, PriorityMessage, Terminated};
    for (first, second, expected) in [
        (OperatorStop, PriorityMessage, OperatorStop),
        (Terminated, PriorityMessage, Terminated),
        (PriorityMessage, OperatorStop, OperatorStop),
    ] {
        let imap = empty_interrupt_map();
        let mut rx = watch_agent(&imap, "race-target");
        saturn::interrupt::signal(&imap, "race-target", first);
        saturn::interrupt::signal(&imap, "race-target", second);
        assert_eq!(
            *rx.borrow_and_update(),
            Some(expected),
            "{first:?} then {second:?}"
        );
    }
}

#[test]
fn interrupt_cause_variants_have_correct_framing_and_wire_strings() {
    // Only OperatorStop carries framing (next-turn notice + INTERRUPTED badge).
    let stop = InterruptCause::OperatorStop.history_framing();
    assert!(stop.is_some_and(|s| s.contains("stopped by operator")));
    // PriorityMessage is a silent merge: no framing/badge; still a real turn.
    assert_eq!(InterruptCause::PriorityMessage.history_framing(), None);
    assert!(InterruptCause::PriorityMessage.is_silent_merge());
    assert!(!InterruptCause::OperatorStop.is_silent_merge());
    // Terminated: `None` framing skips the history-write + `AgentInterrupted` SSE emit.
    assert_eq!(InterruptCause::Terminated.history_framing(), None);
    assert!(!InterruptCause::Terminated.is_silent_merge());

    assert_eq!(InterruptCause::PriorityMessage.as_str(), "priority_message");
    assert_eq!(InterruptCause::OperatorStop.as_str(), "operator_stop");
    assert_eq!(InterruptCause::Terminated.as_str(), "terminated");
}

#[tokio::test]
async fn http_stop_endpoint_round_trip() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "victim", None).await;
    let uri = format!("/api/v1/agents/{}/stop", agent.id);

    let body = api.call(Method::POST, &uri, None).await.ok();
    assert_eq!(body["stopped"], true);
    assert_eq!(body["was_executing"], false);
    assert_eq!(body["obligations_failed"], 0);
    api.call(Method::POST, "/api/v1/agents/no-such-id/stop", None)
        .await
        .is(StatusCode::NOT_FOUND);
    set_status(&pool, &agent.id, AgentStatus::Terminated).await;
    api.call(Method::POST, &uri, None)
        .await
        .is(StatusCode::CONFLICT);
}

/// The real handler stops every non-terminated agent, sums their failed
/// obligations, and emits exactly one `AgentsStoppedAll`.
#[tokio::test]
async fn http_stop_all_fans_out_to_every_non_terminated_agent() {
    for live in [true, false] {
        let (app, pool, events) = test_app_with_events().await;
        let api = Api::login(&app, "test_user").await;
        let mut stopped_ids = Vec::new();
        if live {
            let a = create_test_agent(&pool, "a", None).await;
            let b = create_test_agent(&pool, "b", None).await;
            set_status(&pool, &b.id, AgentStatus::Executing).await;
            create_test_callback(&pool, &a.id, Some(&b.id), 30).await;
            stopped_ids = vec![a.id, b.id];
        }
        let dead = create_test_agent(&pool, "ghost", None).await;
        set_status(&pool, &dead.id, AgentStatus::Terminated).await;
        let mut rx = events.subscribe();

        let body = api
            .call(Method::POST, "/api/v1/agents/stop-all", None)
            .await
            .ok();
        let expected = stopped_ids.len();
        assert_eq!(body["stopped"], expected, "live={live}");
        assert_eq!(
            body["obligations_failed_total"],
            if live { 1 } else { 0 },
            "live={live}: obligations_failed_total counts the asker→responder callback"
        );
        let events = drain(&mut rx);
        let mut per_agent: Vec<&String> = events
            .iter()
            .filter_map(|ev| match ev {
                SystemEvent::AgentStopped { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        per_agent.sort();
        stopped_ids.sort();
        assert_eq!(
            per_agent,
            stopped_ids.iter().collect::<Vec<_>>(),
            "live={live}: terminated agents are skipped"
        );
        let all: Vec<usize> = events
            .iter()
            .filter_map(|ev| match ev {
                SystemEvent::AgentsStoppedAll { stopped } => Some(*stopped),
                _ => None,
            })
            .collect();
        assert_eq!(
            all,
            vec![expected],
            "live={live}: exactly one AgentsStoppedAll fires"
        );
    }
}
