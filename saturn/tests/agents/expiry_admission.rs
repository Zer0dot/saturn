use crate::common;

use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType, Urgency};

async fn expire(pool: &db::SqlitePool, agent: &db::Agent) {
    sqlx::query("UPDATE agents SET last_activity = 0, idle_timeout_secs = 1 WHERE id = ?")
        .bind(&agent.id)
        .execute(pool)
        .await
        .unwrap();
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
    let pool = common::test_pool().await;
    let other = common::create_test_agent(&pool, "other", None).await;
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
        let agent = common::create_test_agent(&pool, &format!("stale-{index}"), None).await;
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
                    &MessageSender::System,
                    &agent.id,
                    MessageType::Standard,
                    Urgency::Normal,
                    None,
                    "new work",
                    None,
                    None,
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
                sqlx::query(&format!("UPDATE agents SET {clause} WHERE id = ?"))
                    .bind(&agent.id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
        let (events, mut observed) = tokio::sync::broadcast::channel(16);
        let interrupts = common::empty_interrupt_map();
        let (sender, receiver) = tokio::sync::watch::channel(None);
        interrupts
            .lock()
            .unwrap()
            .insert(agent.id.clone(), sender.into());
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
            db::get_agent(&pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .status,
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
    let pool = common::test_pool().await;
    let from = common::create_test_agent(&pool, "asker", None).await;
    let to = common::create_test_agent(&pool, "recipient", None).await;
    expire(&pool, &to).await;
    let (callback, _) = ask(&pool, &from, &to).await.unwrap();
    assert!(!db::claim_idle_agent_expiry(&pool, &to.id, 1).await.unwrap());
    let (events, _) = tokio::sync::broadcast::channel(16);
    saturn::lifecycle::terminate(
        &pool,
        &events,
        &Default::default(),
        &common::empty_interrupt_map(),
        &to.id,
        "test",
    )
    .await
    .unwrap();
    let callback = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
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
        let pool = common::test_pool().await;
        let from = common::create_test_agent(&pool, "asker", None).await;
        let to = common::create_test_agent(&pool, "recipient", None).await;
        let doomed = if terminate_sender { &from } else { &to };
        let (events, _) = tokio::sync::broadcast::channel(16);
        saturn::lifecycle::terminate(
            &pool,
            &events,
            &Default::default(),
            &common::empty_interrupt_map(),
            &doomed.id,
            "test",
        )
        .await
        .unwrap();
        assert!(matches!(
            ask(&pool, &from, &to).await,
            Err(sqlx::Error::RowNotFound)
        ));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM callbacks")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "rejected admission must not leave half a callback"
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "rejected admission must not leave half a message");
    }
}

#[tokio::test]
async fn concurrent_admission_waiting_on_terminal_writer_observes_terminal_commit() {
    use futures::poll;
    let pool = common::test_pool().await;
    let from = common::create_test_agent(&pool, "asker", None).await;
    let to = common::create_test_agent(&pool, "recipient", None).await;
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
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM callbacks")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn thin_readiness_preserves_full_query_order_flags_and_workstream_filter() {
    let pool = common::test_pool().await;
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
        let agent = common::create_test_agent(&pool, name, None).await;
        sqlx::query("UPDATE agents SET system_prompt = ?, workstream = 'selected' WHERE id = ?")
            .bind("large-prompt".repeat(10000))
            .bind(&agent.id)
            .execute(&pool)
            .await
            .unwrap();
        db::create_message(
            &pool,
            &sender,
            &agent.id,
            MessageType::Standard,
            urgency,
            stream.or(Some("selected")),
            "work",
            None,
            None,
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
