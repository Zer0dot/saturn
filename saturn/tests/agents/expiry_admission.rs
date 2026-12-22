use crate::common::{
    agent_row, callback_row, create_test_agent, empty_interrupt_map, exec, scalar, terminate,
    test_pool,
};
use crate::support::watch_agent;

use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, Urgency};

async fn expire(pool: &db::SqlitePool, agent: &db::Agent) {
    let sql = "UPDATE agents SET last_activity = 0, idle_timeout_secs = 1 WHERE id = ?";
    exec(pool, sql, &[&agent.id]).await;
}

async fn ask(
    pool: &db::SqlitePool,
    from: &db::Agent,
    to: &db::Agent,
) -> Result<(db::Callback, db::Message), sqlx::Error> {
    db::create_callback_request_message(
        pool,
        &MessageSender::Agent(from.id.clone()),
        &to.id,
        60,
        None,
        Urgency::Normal,
        "request",
        None,
    )
    .await
}

#[tokio::test]
async fn stale_expiry_scan_rechecks_every_eligibility_condition() {
    let pool = test_pool().await;
    let other = create_test_agent(&pool, "other", None).await;
    for (index, change) in [
        "inbox",
        "executing",
        "workstream",
        "immortal",
        "recent",
        "outgoing",
        "incoming",
    ]
    .iter()
    .enumerate()
    {
        let agent = create_test_agent(&pool, &format!("stale-{index}"), None).await;
        expire(&pool, &agent).await;
        assert!(db::list_agents_for_termination(&pool, 1)
            .await
            .unwrap()
            .iter()
            .any(|a| a.id == agent.id));
        match *change {
            "inbox" => {
                db::create_message(
                    &pool,
                    db::NewMessage::new(&MessageSender::System, &agent.id, "new work"),
                )
                .await
                .unwrap();
            }
            "outgoing" => {
                ask(&pool, &agent, &other).await.unwrap();
            }
            "incoming" => {
                ask(&pool, &other, &agent).await.unwrap();
            }
            status => {
                let clause = match status {
                    "executing" => "status = 'executing'",
                    "workstream" => "workstream = 'new-workstream'",
                    "immortal" => "idle_timeout_secs = 0",
                    "recent" => "last_activity = strftime('%s', 'now')",
                    _ => unreachable!(),
                };
                let sql = format!("UPDATE agents SET {clause} WHERE id = ?");
                exec(&pool, &sql, &[&agent.id]).await;
            }
        }
        let (events, mut observed) = tokio::sync::broadcast::channel(16);
        let interrupts = empty_interrupt_map();
        let receiver = watch_agent(&interrupts, &agent.id);
        let outcome = saturn::lifecycle::terminate_if_expired(
            &pool,
            &events,
            &Default::default(),
            &interrupts,
            &agent.id,
            1,
        )
        .await
        .unwrap();
        assert!(
            !outcome.transitioned,
            "stale {change} candidate must not terminate"
        );
        assert_ne!(
            agent_row(&pool, &agent.id).await.status,
            AgentStatus::Terminated
        );
        assert!(
            receiver.borrow().is_none(),
            "rejected expiry must not interrupt {change}"
        );
        assert!(
            observed.try_recv().is_err(),
            "rejected expiry must not emit terminal events"
        );
    }
}

#[tokio::test]
async fn callback_admission_before_expiry_blocks_it_then_forced_terminal_sweeps() {
    let pool = test_pool().await;
    let from = create_test_agent(&pool, "asker", None).await;
    let to = create_test_agent(&pool, "recipient", None).await;
    expire(&pool, &to).await;
    let (callback, _) = ask(&pool, &from, &to).await.unwrap();
    assert!(!db::claim_idle_agent_expiry(&pool, &to.id, 1).await.unwrap());
    let (events, _) = tokio::sync::broadcast::channel(16);
    terminate(&pool, &events, &to.id, "test").await;
    let callback = callback_row(&pool, &callback.id).await;
    assert_eq!(callback.status, CallbackStatus::Failed);
    assert_eq!(
        callback.fail_reason.as_deref(),
        Some("responder_terminated")
    );
    assert!(matches!(
        ask(&pool, &from, &to).await,
        Err(sqlx::Error::RowNotFound)
    ));
}

#[tokio::test]
async fn terminated_asker_or_recipient_cannot_admit_a_new_pending_obligation() {
    for terminate_sender in [false, true] {
        let pool = test_pool().await;
        let from = create_test_agent(&pool, "asker", None).await;
        let to = create_test_agent(&pool, "recipient", None).await;
        let doomed = if terminate_sender { &from } else { &to };
        let (events, _) = tokio::sync::broadcast::channel(16);
        terminate(&pool, &events, &doomed.id, "test").await;
        assert!(matches!(
            ask(&pool, &from, &to).await,
            Err(sqlx::Error::RowNotFound)
        ));
        let count: i64 = scalar(&pool, "SELECT count(*) FROM callbacks", &[]).await;
        assert_eq!(
            count, 0,
            "rejected admission must not leave half a callback"
        );
        let count: i64 = scalar(&pool, "SELECT count(*) FROM messages", &[]).await;
        assert_eq!(count, 0, "rejected admission must not leave half a message");
    }
}

#[tokio::test]
async fn concurrent_admission_waiting_on_terminal_writer_observes_terminal_commit() {
    use futures::poll;
    let pool = test_pool().await;
    let from = create_test_agent(&pool, "asker", None).await;
    let to = create_test_agent(&pool, "recipient", None).await;
    let mut writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
        .bind(&to.id)
        .execute(&mut *writer)
        .await
        .unwrap();
    let mut admission = Box::pin(ask(&pool, &from, &to));
    assert!(
        poll!(admission.as_mut()).is_pending(),
        "admission must wait for the terminal writer"
    );
    writer.commit().await.unwrap();
    assert!(matches!(admission.await, Err(sqlx::Error::RowNotFound)));
    let count: i64 = scalar(&pool, "SELECT count(*) FROM callbacks", &[]).await;
    assert_eq!(count, 0);
}

#[tokio::test]
async fn thin_readiness_preserves_full_query_order_flags_and_workstream_filter() {
    let pool = test_pool().await;
    for (name, sender, urgency, stream) in [
        ("normal", MessageSender::System, Urgency::Normal, None),
        ("machine", MessageSender::System, Urgency::Priority, None),
        (
            "human",
            MessageSender::User(db::SYSTEM_USER_ID.into()),
            Urgency::Priority,
            None,
        ),
        (
            "hidden",
            MessageSender::System,
            Urgency::Normal,
            Some("wrong"),
        ),
    ] {
        let agent = create_test_agent(&pool, name, None).await;
        let sql = "UPDATE agents SET system_prompt = ?, workstream = 'selected' WHERE id = ?";
        exec(&pool, sql, &[&"large-prompt".repeat(10000), &agent.id]).await;
        db::create_message(
            &pool,
            db::NewMessage {
                urgency,
                workstream: stream.or(Some("selected")),
                ..db::NewMessage::new(&sender, &agent.id, "work")
            },
        )
        .await
        .unwrap();
    }
    let thin = db::list_ready_agent_candidates(&pool).await.unwrap();
    let full = db::list_ready_agents(&pool).await.unwrap();
    assert_eq!(thin.len(), 3);
    assert_eq!(
        thin.iter()
            .map(|r| (&r.id, r.user_priority))
            .collect::<Vec<_>>(),
        full.iter()
            .map(|r| (&r.agent.id, r.user_priority))
            .collect::<Vec<_>>()
    );
    assert_eq!(full[0].agent.title, "human");
    assert_eq!(full[1].agent.title, "machine");
    assert!(!format!("{thin:?}").contains("large-prompt"));
}
