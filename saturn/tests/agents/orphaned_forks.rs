//! Ghost-fork regression coverage: `lifecycle::reap_orphaned_forks` (boot
//! reap of forks whose auto-termination can never fire) and
//! `dispatcher::halt_fork_on_llm_error` (LLM error terminates a fork instead
//! of parking it Errored forever). Both must fail the spawn callback and
//! drop the fork from the graph.

use saturn::config::WorkspaceConfig;
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use tokio::sync::broadcast;

use crate::common::{create_test_agent, test_pool};

async fn make_fork(pool: &sqlx::SqlitePool, asker_id: &str, title: &str) -> (String, String) {
    let fork = db::create_ephemeral_agent(
        pool, title, None, None, None, None, None, None, asker_id, None,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        pool,
        db::NewCallback {
            question: Some("q"),
            ..db::NewCallback::new(
                &MessageSender::Agent(asker_id.to_string()),
                Some(&fork.id),
                60,
            )
        },
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(pool, &fork.id, &cb.id)
        .await
        .unwrap();
    (fork.id, cb.id)
}

async fn set_errored(pool: &sqlx::SqlitePool, id: &str, msg: &str) {
    db::transition_agent_status(pool, id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
    assert!(db::set_agent_errored(pool, id, msg).await.unwrap());
}

async fn reap(pool: &sqlx::SqlitePool) -> usize {
    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    saturn::lifecycle::reap_orphaned_forks(
        pool,
        &tx,
        &WorkspaceConfig::default(),
        &crate::common::empty_interrupt_map(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn reap_terminates_errored_fork_and_fails_spawn_callback() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = make_fork(&pool, &asker.id, "ghost").await;
    set_errored(&pool, &fork_id, "LLM error: 400").await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    let reaped = saturn::lifecycle::reap_orphaned_forks(
        &pool,
        &tx,
        &WorkspaceConfig::default(),
        &crate::common::empty_interrupt_map(),
    )
    .await
    .unwrap();
    assert_eq!(reaped, 1);

    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Terminated);
    let cb = db::get_callback(&pool, &cb_id).await.unwrap().unwrap();
    assert_eq!(cb.status, CallbackStatus::Failed);

    let (nodes, _) = db::get_graph_data(&pool).await.unwrap();
    assert!(
        !nodes.iter().any(|n| n.id == fork_id),
        "ghost still in graph"
    );

    // Wire contract: status_changed{terminated} precedes agent.terminated.
    let mut status_terminated_at = None;
    let mut terminated_at = None;
    let mut idx = 0;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            SystemEvent::AgentStatusChanged { ref id, ref status }
                if id == &fork_id && status == "terminated" =>
            {
                status_terminated_at = Some(idx);
            }
            SystemEvent::AgentTerminated { ref id, ref reason } if id == &fork_id => {
                assert_eq!(reason, "ephemeral_orphaned");
                terminated_at = Some(idx);
            }
            _ => {}
        }
        idx += 1;
    }
    let (st, term) = (status_terminated_at.unwrap(), terminated_at.unwrap());
    assert!(st < term, "status_changed must precede agent.terminated");
}

#[tokio::test]
async fn reap_skips_idle_fork_with_its_question_still_queued() {
    // Alive fork mid-ask: the dispatcher will hand it the question, and its
    // answer settles the callback. The reaper must not race that.
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = make_fork(&pool, &asker.id, "alive").await;
    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: db::MessageType::CallbackRequest,
            callback_id: Some(&cb_id),
            ..db::NewMessage::new(&MessageSender::Agent(asker.id.clone()), &fork_id, "q")
        },
    )
    .await
    .unwrap();

    assert_eq!(reap(&pool).await, 0);
    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Idle);
}

/// A fork answers only by taking a turn, and nothing pings one. Idle with an
/// empty inbox and no outstanding ask of its own, it can never answer — so
/// the reaper must free its asker instead of leaving it waiting forever.
#[tokio::test]
async fn reap_terminates_an_idle_fork_with_nothing_left_to_dispatch() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = make_fork(&pool, &asker.id, "stranded").await;

    assert_eq!(reap(&pool).await, 1);
    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Terminated);
    let cb = db::get_callback(&pool, &cb_id).await.unwrap().unwrap();
    assert_eq!(
        cb.status,
        db::CallbackStatus::Failed,
        "the asker must learn the fork can't answer"
    );
}

/// A fork waiting on help it delegated is woken by that reply — not stranded.
#[tokio::test]
async fn reap_skips_idle_fork_awaiting_its_own_delegated_ask() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let helper = create_test_agent(&pool, "helper", None).await;
    let (fork_id, _) = make_fork(&pool, &asker.id, "delegating").await;
    db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("help me"),
            ..db::NewCallback::new(&MessageSender::Agent(fork_id.clone()), Some(&helper.id), 60)
        },
    )
    .await
    .unwrap();

    assert_eq!(reap(&pool).await, 0);
    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Idle);
}

#[tokio::test]
async fn reap_terminates_fork_whose_spawn_callback_already_resolved() {
    // Callback fulfilled but the auto-terminate was lost (crash window).
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = make_fork(&pool, &asker.id, "leftover").await;
    db::fulfill_callback(&pool, &cb_id).await.unwrap();

    assert_eq!(reap(&pool).await, 1);
    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn reap_terminates_fork_without_spawn_callback() {
    // Crash between create_ephemeral_agent and the callback pin.
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        "half-born",
        None,
        None,
        None,
        None,
        None,
        None,
        &asker.id,
        None,
    )
    .await
    .unwrap();

    assert_eq!(reap(&pool).await, 1);
    let fork = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Terminated);
}

#[tokio::test]
async fn reap_ignores_errored_persistent_agent() {
    // Persistent agents keep the errored+retry affordance.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "persistent", None).await;
    set_errored(&pool, &agent.id, "boom").await;

    assert_eq!(reap(&pool).await, 0);
    let agent = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(agent.status, AgentStatus::Errored);
}

#[tokio::test]
async fn halt_fork_on_llm_error_terminates_and_fails_spawn_callback() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let (fork_id, cb_id) = make_fork(&pool, &asker.id, "fork").await;
    db::transition_agent_status(&pool, &fork_id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    let halted = saturn::dispatcher::halt_fork_on_llm_error(
        &pool,
        &tx,
        &WorkspaceConfig::default(),
        &crate::common::empty_interrupt_map(),
        &fork_id,
        "provider 400",
    )
    .await;
    assert!(halted);

    let fork = db::get_agent(&pool, &fork_id).await.unwrap().unwrap();
    assert_eq!(fork.status, AgentStatus::Terminated);
    // Error cause survives the terminate for post-mortem via the history API.
    assert_eq!(
        fork.error_message.as_deref(),
        Some("LLM error: provider 400")
    );
    let cb = db::get_callback(&pool, &cb_id).await.unwrap().unwrap();
    assert_eq!(cb.status, CallbackStatus::Failed);

    // Asker unblocks: the failed obligation lands in its inbox.
    let inbox = db::get_agent_inbox(&pool, &asker.id, false).await.unwrap();
    assert!(
        inbox
            .iter()
            .any(|m| m.msg_type == MessageType::CallbackFailed
                && m.callback_id.as_deref() == Some(cb_id.as_str())),
        "asker inbox missing callback_failed delivery"
    );

    let mut saw_terminated_reason = None;
    while let Ok(ev) = rx.try_recv() {
        if let SystemEvent::AgentTerminated { id, reason } = ev {
            if id == fork_id {
                saw_terminated_reason = Some(reason);
            }
        }
    }
    assert_eq!(
        saw_terminated_reason.as_deref(),
        Some("ephemeral_llm_error")
    );
}
