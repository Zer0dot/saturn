//! Ghost-fork regression coverage: `lifecycle::reap_orphaned_forks` (boot
//! reap of forks whose auto-termination can never fire) and
//! `dispatcher::halt_fork_on_llm_error` (LLM error terminates a fork instead
//! of parking it Errored forever). Both must fail the spawn callback and
//! drop the fork from the graph.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, drain, empty_interrupt_map, fork,
    test_pool,
};
use crate::support::set_status;

/// Fork of `asker` owing it a pinned ask.
async fn pinned_fork(pool: &SqlitePool, asker: &db::Agent, title: &str) -> (String, String) {
    let fork = fork(pool, title, asker, None).await;
    let sender = MessageSender::Agent(asker.id.clone());
    let cb = ask_callback(pool, &sender, Some(&fork.id), 60, "q").await;
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork.id, cb.id)
}

async fn set_errored(pool: &SqlitePool, id: &str, msg: &str) {
    set_status(pool, id, AgentStatus::Executing).await;
    assert!(db::set_agent_errored(pool, id, msg).await.unwrap());
}

async fn reap(pool: &SqlitePool, events: &broadcast::Sender<SystemEvent>) -> usize {
    saturn::lifecycle::reap_orphaned_forks(
        pool,
        events,
        &WorkspaceConfig::default(),
        &empty_interrupt_map(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn reap_terminates_errored_fork_and_fails_spawn_callback() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = pinned_fork(&pool, &asker, "ghost").await;
    set_errored(&pool, &fork_id, "LLM error: 400").await;
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);

    assert_eq!(reap(&pool, &tx).await, 1);
    assert_eq!(
        agent_row(&pool, &fork_id).await.status,
        AgentStatus::Terminated
    );
    assert_eq!(
        callback_row(&pool, &cb_id).await.status,
        CallbackStatus::Failed
    );
    let (nodes, _) = db::get_graph_data(&pool).await.unwrap();
    assert!(
        !nodes.iter().any(|n| n.id == fork_id),
        "ghost still in graph"
    );

    let events = drain(&mut rx);
    let status_at = events.iter().rposition(|ev| {
        matches!(ev,
        SystemEvent::AgentStatusChanged { id, status } if *id == fork_id && status == "terminated")
    });
    let terminated: Vec<(usize, &String)> = events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| match ev {
            SystemEvent::AgentTerminated { id, reason } if *id == fork_id => Some((i, reason)),
            _ => None,
        })
        .collect();
    assert!(terminated.iter().all(|(_, r)| *r == "ephemeral_orphaned"));
    let terminated_at = terminated.last().map(|(i, _)| *i);
    assert!(
        status_at.unwrap() < terminated_at.unwrap(),
        "status_changed must precede agent.terminated"
    );
}

#[derive(Debug)]
enum Fork {
    /// Mid-ask: the dispatcher will hand it the question; do not race that.
    QuestionQueued,
    /// Idle, empty inbox, no ask of its own: it can never answer.
    Stranded,
    /// Waiting on help it delegated; that reply wakes it.
    AwaitingDelegated,
    /// Callback fulfilled but the auto-terminate was lost (crash window).
    CallbackResolved,
    /// Crash between create_ephemeral_agent and the callback pin.
    Unpinned,
    /// Persistent agents keep the errored+retry affordance.
    PersistentErrored,
}

#[tokio::test]
async fn reap_orphaned_forks_matrix() {
    use AgentStatus::{Errored, Idle, Terminated};
    for (case, reaped, status, failed_cb) in [
        (Fork::QuestionQueued, 0, Idle, false),
        (Fork::Stranded, 1, Terminated, true),
        (Fork::AwaitingDelegated, 0, Idle, false),
        (Fork::CallbackResolved, 1, Terminated, false),
        (Fork::Unpinned, 1, Terminated, false),
        (Fork::PersistentErrored, 0, Errored, false),
    ] {
        let pool = test_pool().await;
        let asker = create_test_agent(&pool, "asker", None).await;
        let (id, cb) = match case {
            Fork::Unpinned => (fork(&pool, "half-born", &asker, None).await.id, None),
            Fork::PersistentErrored => {
                set_errored(&pool, &asker.id, "boom").await;
                (asker.id.clone(), None)
            }
            _ => {
                let (id, cb) = pinned_fork(&pool, &asker, "fork").await;
                (id, Some(cb))
            }
        };
        match case {
            Fork::QuestionQueued => {
                let sender = MessageSender::Agent(asker.id.clone());
                let message = db::NewMessage {
                    msg_type: MessageType::CallbackRequest,
                    callback_id: cb.as_deref(),
                    ..db::NewMessage::new(&sender, &id, "q")
                };
                db::create_message(&pool, message).await.unwrap();
            }
            Fork::AwaitingDelegated => {
                let helper = create_test_agent(&pool, "helper", None).await;
                let fork_sender = MessageSender::Agent(id.clone());
                ask_callback(&pool, &fork_sender, Some(&helper.id), 60, "help me").await;
            }
            Fork::CallbackResolved => {
                db::fulfill_callback(&pool, cb.as_deref().unwrap())
                    .await
                    .unwrap();
            }
            _ => {}
        }

        let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
        assert_eq!(reap(&pool, &tx).await, reaped, "{case:?}");
        assert_eq!(agent_row(&pool, &id).await.status, status, "{case:?}");
        if failed_cb {
            assert_eq!(
                callback_row(&pool, cb.as_deref().unwrap()).await.status,
                CallbackStatus::Failed,
                "{case:?}: the asker must learn the fork can't answer"
            );
        }
    }
}

#[tokio::test]
async fn halt_fork_on_llm_error_terminates_and_fails_spawn_callback() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = pinned_fork(&pool, &asker, "fork").await;
    set_status(&pool, &fork_id, AgentStatus::Executing).await;
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);

    let halted = saturn::dispatcher::halt_fork_on_llm_error(
        &pool,
        &tx,
        &WorkspaceConfig::default(),
        &empty_interrupt_map(),
        &fork_id,
        "provider 400",
    )
    .await;
    assert!(halted);

    let fork = agent_row(&pool, &fork_id).await;
    assert_eq!(fork.status, AgentStatus::Terminated);
    // Error cause survives the terminate for post-mortem via the history API.
    assert_eq!(
        fork.error_message.as_deref(),
        Some("LLM error: provider 400")
    );
    assert_eq!(
        callback_row(&pool, &cb_id).await.status,
        CallbackStatus::Failed
    );
    let inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(cb_id.as_str())),
        "asker inbox missing callback_failed delivery"
    );
    let reason = drain(&mut rx).into_iter().rev().find_map(|ev| match ev {
        SystemEvent::AgentTerminated { id, reason } if id == fork_id => Some(reason),
        _ => None,
    });
    assert_eq!(reason.as_deref(), Some("ephemeral_llm_error"));
}
