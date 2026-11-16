use saturn::db::{self, AgentStatus, MessageSender, MessageType, Urgency};
use saturn::dispatcher::ping::build_ping_payload;

async fn reminder_fixture() -> (db::SqlitePool, db::Agent, String, db::Message) {
    let pool = crate::common::test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    let callback = db::create_callback(
        &pool,
        &MessageSender::Agent(parent.id),
        Some(&recipient.id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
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
        let server = wiremock::MockServer::start().await;
        let ctx =
            super::redispatch_skip::executor_for(pool.clone(), format!("{}/", server.uri()), model);
        let (_tx, rx) = tokio::sync::watch::channel(None);
        assert!(matches!(
            ctx.execute(agent.clone(), rx).await,
            Err(saturn::executor::ExecutorError::NoMessage)
        ));
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(db::get_history_messages(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            db::get_callback(&pool, &callback)
                .await
                .unwrap()
                .unwrap()
                .status,
            db::CallbackStatus::Pending
        );
    }
}

#[tokio::test]
async fn overtaking_work_reaches_actual_provider_without_old_reminder() {
    let (pool, agent, callback, reminder) = reminder_fixture().await;
    crate::common::create_test_message(&pool, &agent.id, "CURRENT_REAL_WORK").await;
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    let server = wiremock::MockServer::start().await;
    let ctx = super::redispatch_skip::executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    );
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
        db::get_callback(&pool, &callback)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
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
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Executing
    );
    db::fulfill_callback(&pool, &callback).await.unwrap();
    let server = wiremock::MockServer::start().await;
    let ctx = super::redispatch_skip::executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    );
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
        &MessageSender::System,
        &agent.id,
        MessageType::System,
        Urgency::Normal,
        None,
        "SYSTEM REMINDER: unrelated notice",
        None,
        None,
    )
    .await
    .unwrap();
    let user = db::create_message(
        &pool,
        &MessageSender::User("synthetic".into()),
        &agent.id,
        MessageType::Standard,
        Urgency::Normal,
        None,
        "SYSTEM REMINDER: user text",
        None,
        None,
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
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode},
    };
    use tower::ServiceExt;
    for stop in [false, true] {
        let (app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let cookie = crate::common::make_test_cookie(&app, "handoff-user")
            .await
            .unwrap();
        let parent = crate::common::create_test_agent(&state.pool, "parent", None).await;
        let agent = crate::common::create_test_agent(&state.pool, "recipient", None).await;
        let callback = db::create_callback(
            &state.pool,
            &MessageSender::Agent(parent.id),
            Some(&agent.id),
            1,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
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
        let route = if stop { "stop" } else { "priority" };
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/agents/{}/{route}", agent.id))
                    .header("Cookie", cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"payload":"PRIORITY_WORK"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status() == StatusCode::OK || response.status() == StatusCode::CREATED);
        assert_eq!(
            *rx.borrow(),
            Some(if stop {
                saturn::interrupt::InterruptCause::OperatorStop
            } else {
                saturn::interrupt::InterruptCause::PriorityMessage
            })
        );
        let server = wiremock::MockServer::start().await;
        let mut ctx = super::redispatch_skip::executor_for(
            state.pool.clone(),
            format!("{}/", server.uri()),
            "ollama::llama3.2",
        );
        ctx.interrupt_map = state.interrupt_map.clone();
        ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(!format!("{history:?}").contains("SYSTEM REMINDER:"));
        if stop {
            assert_eq!(
                db::get_callback(&state.pool, &callback.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                db::CallbackStatus::Failed
            );
        } else {
            assert_eq!(
                db::get_next_message(&state.pool, &agent.id, None)
                    .await
                    .unwrap()
                    .unwrap()
                    .urgency,
                Urgency::Priority
            );
        }
    }
}

#[tokio::test]
async fn queued_terminal_consumption_emits_each_exact_id_and_priority_emits_none() {
    for terminal in [false, true] {
        let pool = crate::common::test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "recipient", None).await;
        let mut ids = Vec::new();
        for payload in ["first", "second"] {
            ids.push(
                db::create_message(
                    &pool,
                    &MessageSender::User("synthetic".into()),
                    &agent.id,
                    MessageType::Standard,
                    Urgency::Normal,
                    None,
                    payload,
                    None,
                    None,
                )
                .await
                .unwrap()
                .id,
            );
        }
        let interrupts = Default::default();
        let (claim, rx) = saturn::dispatcher::claim_dispatch_turn(&pool, &interrupts, &agent.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.messages().len(), 2);
        saturn::interrupt::signal(
            &interrupts,
            &agent.id,
            if terminal {
                saturn::interrupt::InterruptCause::OperatorStop
            } else {
                saturn::interrupt::InterruptCause::PriorityMessage
            },
        );
        let server = wiremock::MockServer::start().await;
        let mut ctx = super::redispatch_skip::executor_for(
            pool.clone(),
            format!("{}/", server.uri()),
            "ollama::llama3.2",
        );
        ctx.interrupt_map = interrupts;
        let mut events = ctx.events.subscribe();
        ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
        let mut processed = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let saturn::events::SystemEvent::MessageProcessed { id, agent_id } = event {
                assert_eq!(agent_id, agent.id);
                processed.push(id);
            }
        }
        if terminal {
            assert_eq!(processed, ids);
        } else {
            assert!(processed.is_empty());
        }
        for id in &ids {
            assert_eq!(
                db::get_message(&pool, id).await.unwrap().unwrap().processed,
                terminal
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn idle_stop_during_reserved_blocked_claim_does_not_consume_future_work() {
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode},
    };
    use tower::ServiceExt;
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
    let (_, mut state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    state.pool = pool.clone();
    let app = saturn::api::router(state.clone());
    let cookie = crate::common::make_test_cookie(&app, "reserved-idle-user")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&pool, "recipient", None).await;
    let message = crate::common::create_test_message(&pool, &agent.id, "future work").await;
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
    crate::common::wait_until(
        "claim reserves the turn slot",
        crate::common::WAIT_DEADLINE,
        || async { state.interrupt_map.lock().unwrap().contains_key(&agent.id) },
    )
    .await;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/agents/{}/stop", agent.id))
        .header("Cookie", cookie)
        .header("Host", "localhost")
        .header("Origin", crate::common::TEST_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let stop = tokio::spawn(app.oneshot(request));
    // Release the lock only once the stop holds a connection queued behind it.
    crate::common::wait_until(
        "stop reaches the locked database",
        crate::common::WAIT_DEADLINE,
        || async { stop.is_finished() || crate::common::connections_in_use(&pool) >= 2 },
    )
    .await;
    lock.commit().await.unwrap();
    let response = stop.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result = crate::common::body_json(response).await;
    assert_eq!(result["was_executing"], false);
    let (claimed, rx) = claim.await.unwrap().unwrap().unwrap();
    assert!(rx.borrow().is_none());
    assert_eq!(claimed.messages()[0].id, message.id);
    assert!(
        !db::get_message(&pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

#[tokio::test]
async fn executor_defers_owned_reminder_then_resumes_once_with_current_callback() {
    use serde_json::json;
    use wiremock::{matchers::method, Mock, ResponseTemplate};

    let (pool, agent, callback, _) = reminder_fixture().await;
    let last_ping = chrono::Utc::now().timestamp() - 100;
    sqlx::query("UPDATE callbacks SET last_pinged_at = ? WHERE id = ?")
        .bind(last_ping)
        .bind(&callback)
        .execute(&pool)
        .await
        .unwrap();
    let server = wiremock::MockServer::start().await;
    let response = |delta: serde_json::Value, finish: &str| {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "reminder-test", "object": "chat.completion.chunk",
                    "created": 0, "model": "gpt-4o",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
                })
            ))
    };
    Mock::given(method("POST"))
        .respond_with(response(
            json!({"role": "assistant", "tool_calls": [{
                "index": 0, "id": "defer-call", "type": "function",
                "function": {"name": "defer_callback_reminders", "arguments": json!({
                    "callback_id": callback, "defer_for_secs": 60
                }).to_string()}
            }]}),
            "tool_calls",
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(response(
            json!({"role": "assistant", "content": "Waiting quietly."}),
            "stop",
        ))
        .with_priority(2)
        .mount(&server)
        .await;
    let ctx =
        super::redispatch_skip::executor_for(pool.clone(), format!("{}/", server.uri()), "gpt-4o");
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "test-key".into(),
    );
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
    db::transition_turn_end_to_idle(&pool, &agent.id)
        .await
        .unwrap();
    let pending = db::get_callback(&pool, &callback).await.unwrap().unwrap();
    assert_eq!(pending.status, db::CallbackStatus::Pending);
    assert_eq!(pending.last_pinged_at, Some(last_ping));
    let inbound = db::list_inbound_pending_obligations(&pool, &agent.id)
        .await
        .unwrap();
    assert!(inbound[0].reminder_deferred_until.unwrap() > chrono::Utc::now().timestamp());
    let request_count = server.received_requests().await.unwrap().len();
    assert_eq!(request_count, 2);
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
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        request_count
    );
    assert_eq!(
        db::get_history_messages(&pool, &agent.id)
            .await
            .unwrap()
            .len(),
        history_count
    );
    sqlx::query("UPDATE callbacks SET reminder_deferred_until = 1 WHERE id = ?")
        .bind(&callback)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        db::list_agents_needing_callback_ping(&pool, 30)
            .await
            .unwrap()
            .len(),
        1
    );
    let resumed = db::enqueue_callback_ping(&pool, &agent.id, 30, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.callback_id.as_deref(), Some(callback.as_str()));
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, build_ping_payload)
        .await
        .unwrap()
        .unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute_claimed(agent.clone(), rx, claim).await.unwrap();
    db::transition_turn_end_to_idle(&pool, &agent.id)
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), request_count + 1);
    let current: serde_json::Value =
        serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    let delivery = current["messages"]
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
    assert_eq!(
        db::get_callback(&pool, &callback)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
}
