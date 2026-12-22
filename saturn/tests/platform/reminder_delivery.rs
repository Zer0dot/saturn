use super::redispatch_skip::{executor_for, ollama_executor};
use crate::common::{
    agent_row, callback_row, connections_in_use, create_test_agent, create_test_callback,
    create_test_message, drain, exec, llm_requests, mock_llm, openai_chat_sse, openai_tool_call,
    test_app_with_config_and_state, test_config, test_pool, wait_until, Api, WAIT_DEADLINE,
};
use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus, CallbackStatus, MessageSender, MessageType, Urgency};
use saturn::dispatcher::ping::build_ping_payload;
use saturn::interrupt::InterruptCause;
use serde_json::json;
use wiremock::MockServer;

async fn reminder_fixture() -> (db::SqlitePool, db::Agent, String, db::Message) {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let recipient = create_test_agent(&pool, "recipient", None).await;
    let callback = create_test_callback(&pool, &parent.id, Some(&recipient.id), 60).await;
    let reminder = db::enqueue_callback_ping(&pool, &recipient.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    (pool, recipient, callback.id, reminder)
}

#[tokio::test]
async fn unclaimed_reminder_cannot_leak_to_provider_or_history() {
    for model in ["ollama::llama3.2", "openai::gpt-4o"] {
        let (pool, agent, callback, _) = reminder_fixture().await;
        let server = MockServer::start().await;
        let ctx = executor_for(pool.clone(), format!("{}/", server.uri()), model);
        let (_tx, rx) = tokio::sync::watch::channel(None);
        assert!(
            matches!(
                ctx.execute(agent.clone(), rx).await,
                Err(saturn::executor::ExecutorError::NoMessage)
            ),
            "{model}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "{model}"
        );
        let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
        assert!(history.is_empty(), "{model}");
        let status = callback_row(&pool, &callback).await.status;
        assert_eq!(status, CallbackStatus::Pending, "{model}");
    }
}

#[tokio::test]
async fn overtaking_work_reaches_actual_provider_without_old_reminder() {
    let (pool, agent, callback, reminder) = reminder_fixture().await;
    create_test_message(&pool, &agent.id, "CURRENT_REAL_WORK").await;
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    let server = MockServer::start().await;
    let ctx = ollama_executor(&pool, &server);
    let (_tx, rx) = tokio::sync::watch::channel(None);
    assert!(ctx.execute_claimed(agent.clone(), rx, claim).await.is_err());
    let requests = server.received_requests().await.unwrap();
    assert!(!requests.is_empty());
    let payload = String::from_utf8(requests[0].body.clone()).unwrap();
    assert!(payload.contains("CURRENT_REAL_WORK"));
    assert!(!payload.contains("SYSTEM REMINDER:"));
    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        callback_row(&pool, &callback).await.status,
        CallbackStatus::Pending
    );
}

#[tokio::test]
async fn fulfillment_before_claim_is_silent_but_after_claim_is_a_concurrent_event() {
    let (pool, agent, callback, _) = reminder_fixture().await;
    let copied = db::get_next_message_batch(&pool, &agent.id, None)
        .await
        .unwrap();
    assert_eq!(copied.len(), 1);
    db::fulfill_callback(&pool, &callback).await.unwrap();
    assert!(
        db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::get_history_messages(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());

    let (pool, agent, callback, _) = reminder_fixture().await;
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Executing
    );
    db::fulfill_callback(&pool, &callback).await.unwrap();
    let server = MockServer::start().await;
    let ctx = ollama_executor(&pool, &server);
    let (_tx, rx) = tokio::sync::watch::channel(None);
    assert!(ctx.execute_claimed(agent, rx, claim).await.is_err());
    assert!(
        String::from_utf8(server.received_requests().await.unwrap()[0].body.clone())
            .unwrap()
            .contains("SYSTEM REMINDER:")
    );
}

#[tokio::test]
async fn ordinary_system_notice_and_untrusted_reminder_text_are_not_retracted() {
    let (pool, agent, _, reminder) = reminder_fixture().await;
    let notice = db::create_message(
        &pool,
        db::NewMessage {
            msg_type: MessageType::System,
            ..db::NewMessage::new(
                &MessageSender::System,
                &agent.id,
                "SYSTEM REMINDER: unrelated notice",
            )
        },
    )
    .await
    .unwrap();
    let user = db::create_message(
        &pool,
        db::NewMessage::new(
            &MessageSender::User("synthetic".into()),
            &agent.id,
            "SYSTEM REMINDER: user text",
        ),
    )
    .await
    .unwrap();
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.messages()[0].id, notice.id);
    assert!(db::get_message(&pool, &user.id).await.unwrap().is_some());
    assert!(db::get_message(&pool, &reminder.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn production_dispatch_claim_preserves_priority_and_stop_before_executor_start() {
    for stop in [false, true] {
        let (app, state) = test_app_with_config_and_state(test_config()).await;
        let api = Api::login(&app, "handoff-user").await;
        let parent = create_test_agent(&state.pool, "parent", None).await;
        let agent = create_test_agent(&state.pool, "recipient", None).await;
        let callback = create_test_callback(&state.pool, &parent.id, Some(&agent.id), 1).await;
        db::enqueue_callback_ping(&state.pool, &agent.id, 1, build_ping_payload)
            .await
            .unwrap()
            .unwrap();
        let (claim, rx) =
            saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, &agent.id)
                .await
                .unwrap()
                .unwrap();
        assert!(state.interrupt_map.lock().unwrap().contains_key(&agent.id));
        let (route, cause, status) = if stop {
            ("stop", InterruptCause::OperatorStop, StatusCode::OK)
        } else {
            (
                "priority",
                InterruptCause::PriorityMessage,
                StatusCode::CREATED,
            )
        };
        let uri = format!("/api/v1/agents/{}/{route}", agent.id);
        let reply = api.post(&uri, json!({"payload":"PRIORITY_WORK"})).await;
        reply.is(status);
        assert_eq!(*rx.borrow(), Some(cause), "{route}");
        let server = MockServer::start().await;
        let ctx = saturn::executor::ExecutorContext {
            interrupt_map: state.interrupt_map.clone(),
            ..ollama_executor(&state.pool, &server)
        };
        ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(!format!("{history:?}").contains("SYSTEM REMINDER:"));
        if stop {
            let status = callback_row(&state.pool, &callback.id).await.status;
            assert_eq!(status, CallbackStatus::Failed);
        } else {
            let next = db::get_next_message(&state.pool, &agent.id, None).await;
            assert_eq!(next.unwrap().unwrap().urgency, Urgency::Priority);
        }
    }
}

#[tokio::test]
async fn queued_terminal_consumption_emits_each_exact_id_and_priority_emits_none() {
    for terminal in [false, true] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "recipient", None).await;
        let mut ids = Vec::new();
        for payload in ["first", "second"] {
            let sender = MessageSender::User("synthetic".into());
            let message = db::NewMessage::new(&sender, &agent.id, payload);
            ids.push(db::create_message(&pool, message).await.unwrap().id);
        }
        let interrupts = Default::default();
        let (claim, rx) = saturn::dispatcher::claim_dispatch_turn(&pool, &interrupts, &agent.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.messages().len(), 2);
        let cause = if terminal {
            InterruptCause::OperatorStop
        } else {
            InterruptCause::PriorityMessage
        };
        saturn::interrupt::signal(&interrupts, &agent.id, cause);
        let server = MockServer::start().await;
        let ctx = saturn::executor::ExecutorContext {
            interrupt_map: interrupts,
            ..ollama_executor(&pool, &server)
        };
        let mut events = ctx.events.subscribe();
        ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
        let mut processed = Vec::new();
        for event in drain(&mut events) {
            if let saturn::events::SystemEvent::MessageProcessed { id, agent_id } = event {
                assert_eq!(agent_id, agent.id);
                processed.push(id);
            }
        }
        let expected = if terminal { ids.clone() } else { Vec::new() };
        assert_eq!(processed, expected, "terminal={terminal}");
        for id in &ids {
            let message = db::get_message(&pool, id).await.unwrap().unwrap();
            assert_eq!(message.processed, terminal, "terminal={terminal}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn idle_stop_during_reserved_blocked_claim_does_not_consume_future_work() {
    let dir = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("handoff.db"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone())
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let (_, mut state) = test_app_with_config_and_state(test_config()).await;
    state.pool = pool.clone();
    let app = saturn::api::router(state.clone());
    let api = Api::login(&app, "reserved-idle-user").await;
    let agent = create_test_agent(&pool, "recipient", None).await;
    let message = create_test_message(&pool, &agent.id, "future work").await;
    let blocker = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let lock = blocker.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let claiming_pool = pool.clone();
    let map = state.interrupt_map.clone();
    let id = agent.id.clone();
    let claim = tokio::spawn(async move {
        saturn::dispatcher::claim_dispatch_turn(&claiming_pool, &map, &id).await
    });
    wait_until("claim reserves the turn slot", WAIT_DEADLINE, || async {
        state.interrupt_map.lock().unwrap().contains_key(&agent.id)
    })
    .await;
    let uri = format!("/api/v1/agents/{}/stop", agent.id);
    let stop = tokio::spawn(async move { api.call(Method::POST, &uri, None).await });
    // Release the lock only once the stop holds a connection queued behind it.
    wait_until(
        "stop reaches the locked database",
        WAIT_DEADLINE,
        || async { stop.is_finished() || connections_in_use(&pool) >= 2 },
    )
    .await;
    lock.commit().await.unwrap();
    let result = stop.await.unwrap().ok();
    assert_eq!(result["was_executing"], false);
    let (claimed, rx) = claim.await.unwrap().unwrap().unwrap();
    assert!(rx.borrow().is_none());
    assert_eq!(claimed.messages()[0].id, message.id);
    let message = db::get_message(&pool, &message.id).await.unwrap().unwrap();
    assert!(!message.processed);
}

#[tokio::test]
async fn executor_defers_owned_reminder_then_resumes_once_with_current_callback() {
    let (pool, agent, callback, _) = reminder_fixture().await;
    let last_ping = chrono::Utc::now().timestamp() - 100;
    let sql = "UPDATE callbacks SET last_pinged_at = ? WHERE id = ?";
    exec(&pool, sql, &[&last_ping.to_string(), &callback]).await;
    let defer = json!({"callback_id": callback, "defer_for_secs": 60});
    let call = openai_tool_call(0, "defer-call", "defer_callback_reminders", defer);
    let wait = openai_chat_sse("Waiting quietly.", &[]);
    let server = mock_llm(vec![openai_chat_sse("", &[call]), wait.clone(), wait]).await;
    let ctx = executor_for(pool.clone(), format!("{}/", server.uri()), "gpt-4o");
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "test-key".into(),
    );
    let run_claimed = || async {
        let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
            .await
            .unwrap()
            .unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(None);
        ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
        db::transition_turn_end_to_idle(&pool, &agent.id)
            .await
            .unwrap();
    };
    run_claimed().await;
    let pending = callback_row(&pool, &callback).await;
    assert_eq!(pending.status, CallbackStatus::Pending);
    assert_eq!(pending.last_pinged_at, Some(last_ping));
    let inbound = db::list_inbound_pending_obligations(&pool, &agent.id)
        .await
        .unwrap();
    assert!(inbound[0].reminder_deferred_until.unwrap() > chrono::Utc::now().timestamp());
    assert_eq!(llm_requests(&server).await.len(), 2);
    let history_count = db::get_history_messages(&pool, &agent.id)
        .await
        .unwrap()
        .len();
    for _ in 0..3 {
        assert!(db::list_agents_needing_callback_ping(&pool, 30)
            .await
            .unwrap()
            .is_empty());
        assert!(
            db::enqueue_callback_ping(&pool, &agent.id, 30, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(llm_requests(&server).await.len(), 2);
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(history.len(), history_count);

    let sql = "UPDATE callbacks SET reminder_deferred_until = 1 WHERE id = ?";
    exec(&pool, sql, &[&callback]).await;
    let needing = db::list_agents_needing_callback_ping(&pool, 30).await;
    assert_eq!(needing.unwrap().len(), 1);
    let resumed = db::enqueue_callback_ping(&pool, &agent.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.callback_id.as_deref(), Some(callback.as_str()));
    run_claimed().await;
    let requests = llm_requests(&server).await;
    assert_eq!(requests.len(), 3);
    let delivery = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(delivery.contains("SYSTEM REMINDER:"));
    assert!(delivery.contains(&callback));
    assert!(delivery.contains("never fulfill unfinished work"));
    for _ in 0..3 {
        assert!(
            db::enqueue_callback_ping(&pool, &agent.id, 30, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
    }
    let status = callback_row(&pool, &callback).await.status;
    assert_eq!(status, CallbackStatus::Pending);
}
