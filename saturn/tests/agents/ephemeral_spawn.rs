//! `auto_terminate_after_callback`: flag round-trip, `lifecycle::terminate`,
//! auto-termination on the spawn callback only, inbox precedence and pings.

use saturn::db::{self, AgentStatus, MessageSender, MessageType};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, create_test_agent, create_test_callback, drain, empty_interrupt_map, terminate,
    test_pool,
};
use crate::support::{set_status, watch_agent};

/// Child of `parent` whose spawn callback (from `parent`) is pinned.
async fn spawned_child(
    pool: &SqlitePool,
    parent: &db::Agent,
    auto_terminate: bool,
) -> (db::Agent, db::Callback) {
    let child = db::create_agent(
        pool,
        db::NewAgent {
            parent_id: Some(&parent.id),
            auto_terminate_after_callback: auto_terminate,
            ..db::NewAgent::new("child")
        },
    )
    .await
    .unwrap();
    let cb = create_test_callback(pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(pool, &child.id, &cb.id)
        .await
        .unwrap();
    (child, cb)
}

async fn auto_terminate(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    imap: &saturn::InterruptMap,
    agent_id: &str,
    callback_id: &str,
) -> bool {
    saturn::lifecycle::maybe_auto_terminate_after_callback(
        pool,
        events,
        &Default::default(),
        imap,
        agent_id,
        callback_id,
    )
    .await
    .unwrap()
}

async fn pingable(pool: &SqlitePool, id: &str) -> bool {
    let needing = db::list_agents_needing_callback_ping(pool, 1)
        .await
        .unwrap();
    needing.iter().any(|a| a.id == id)
}

#[tokio::test]
async fn auto_terminate_flag_and_spawn_callback_round_trip() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let child = db::create_agent(
        &pool,
        db::NewAgent {
            auto_terminate_after_callback: true,
            ..db::NewAgent::new("ephemeral")
        },
    )
    .await
    .unwrap();
    assert!(child.auto_terminate_after_callback);
    assert!(child.spawn_callback_id.is_none());
    assert!(
        agent_row(&pool, &child.id)
            .await
            .auto_terminate_after_callback
    );

    let cb = create_test_callback(&pool, &parent.id, Some(&child.id), 60).await;
    db::set_agent_spawn_callback_id(&pool, &child.id, &cb.id)
        .await
        .unwrap();
    let reread = agent_row(&pool, &child.id).await;
    assert_eq!(reread.spawn_callback_id.as_deref(), Some(cb.id.as_str()));
}

#[tokio::test]
async fn lifecycle_terminate_emits_agent_terminated_and_is_idempotent() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "doomed", None).await;
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(32);

    let outcome = terminate(&pool, &tx, &agent.id, "ephemeral_completed").await;
    assert!(outcome.transitioned);
    assert_eq!(outcome.obligations_failed, 0);
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Terminated
    );
    assert!(
        drain(&mut rx).iter().any(|ev| matches!(ev,
            SystemEvent::AgentTerminated { id, reason }
                if *id == agent.id && reason == "ephemeral_completed")),
        "expected AgentTerminated SSE event"
    );

    let second = terminate(&pool, &tx, &agent.id, "forced").await;
    assert!(!second.transitioned);
}

#[tokio::test]
async fn auto_terminate_fires_only_for_a_flagged_agent_on_its_spawn_callback() {
    for (flag, spawn_cb, fired, status, why) in [
        (
            true,
            true,
            true,
            AgentStatus::Terminated,
            "matching spawn callback",
        ),
        (true, false, false, AgentStatus::Idle, "unrelated callback"),
        (false, true, false, AgentStatus::Idle, "flag unset"),
    ] {
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "parent", None).await;
        let stranger = create_test_agent(&pool, "stranger", None).await;
        let (child, cb) = spawned_child(&pool, &parent, flag).await;
        let unrelated = create_test_callback(&pool, &stranger.id, Some(&child.id), 60).await;
        let callback_id = if spawn_cb { &cb.id } else { &unrelated.id };
        let (tx, _rx) = broadcast::channel::<SystemEvent>(16);

        let got = auto_terminate(&pool, &tx, &empty_interrupt_map(), &child.id, callback_id).await;
        assert_eq!(got, fired, "{why}");
        assert_eq!(agent_row(&pool, &child.id).await.status, status, "{why}");
    }
}

/// Spawn-callback fulfilment exits cleanly, not via interrupt: a Terminated
/// signal, no tombstone framing, status_changed before AgentTerminated.
#[tokio::test]
async fn maybe_auto_terminate_is_a_clean_cut() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let (child, cb) = spawned_child(&pool, &parent, true).await;
    set_status(&pool, &child.id, AgentStatus::Executing).await;
    let (events_tx, mut events_rx) = broadcast::channel::<SystemEvent>(32);
    let imap = empty_interrupt_map();
    let mut interrupt_rx = watch_agent(&imap, &child.id);

    assert!(auto_terminate(&pool, &events_tx, &imap, &child.id, &cb.id).await);

    let cause = *interrupt_rx.borrow_and_update();
    assert_eq!(cause, Some(InterruptCause::Terminated));
    assert_eq!(cause.unwrap().history_framing(), None);

    let mut saw_status_terminated = false;
    let mut saw_agent_terminated = false;
    for ev in drain(&mut events_rx) {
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
                saw_agent_terminated = true;
            }
            SystemEvent::AgentInterrupted { id, .. } if id == child.id => {
                panic!("AgentInterrupted must not fire for terminations");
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

/// callback_request outranks a system reminder, whatever the arrival order,
/// and bypasses the workstream filter.
#[tokio::test]
async fn callback_request_outranks_system_reminder() {
    for (task_workstream, query_workstream, why) in [
        (None, None, "same workstream"),
        (Some("ws-parent"), Some("ws-child"), "across workstreams"),
    ] {
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "parent", None).await;
        let child = create_test_agent(&pool, "child", None).await;
        db::create_message(
            &pool,
            db::NewMessage {
                msg_type: MessageType::System,
                ..db::NewMessage::new(&MessageSender::System, &child.id, "reminder")
            },
        )
        .await
        .unwrap();
        db::create_message(
            &pool,
            db::NewMessage {
                msg_type: MessageType::CallbackRequest,
                workstream: task_workstream,
                ..db::NewMessage::new(
                    &MessageSender::Agent(parent.id.clone()),
                    &child.id,
                    "review this PR",
                )
            },
        )
        .await
        .unwrap();

        let next = db::get_next_message(&pool, &child.id, query_workstream)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{why}: a message is queued"));
        assert_eq!(next.msg_type, MessageType::CallbackRequest, "{why}");
        assert_eq!(next.payload, "review this PR", "{why}");
    }
}

/// An obligation with an empty inbox is pingable; its task message closes it.
#[tokio::test]
async fn obligation_without_task_message_is_the_ping_window() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let (child, cb) = spawned_child(&pool, &parent, true).await;
    assert!(
        pingable(&pool, &child.id).await,
        "an obligation with an empty inbox is pingable"
    );

    db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&cb.id),
            ..db::NewMessage::new(&MessageSender::Agent(parent.id.clone()), &child.id, "task")
        },
    )
    .await
    .unwrap();
    assert!(
        !pingable(&pool, &child.id).await,
        "the unread task message must suppress the ping"
    );
    assert_eq!(agent_row(&pool, &child.id).await.status, AgentStatus::Idle);
}
