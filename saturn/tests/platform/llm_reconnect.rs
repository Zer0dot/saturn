//! Reconnect-retry coverage: wire-shape classification through a REAL genai
//! client against a raw-TCP fake provider (pins the boxed-error shapes the
//! classifier downcasts), the backoff state machine, and the mid-turn
//! `reconnecting` status plumbing.

use futures::StreamExt;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::executor::llm_retry::{
    enter_reconnecting, exit_reconnecting, llm_failure_backoff, RetryState, MAX_AUTOMATIC_RETRIES,
};
use saturn::executor::ExecutorError;
use saturn::interrupt::InterruptCause;
use std::io::{Read, Write};
use tokio::sync::{broadcast, watch};

fn client_for(base_url: String) -> genai::Client {
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut t: genai::ServiceTarget| {
            t.endpoint = genai::resolver::Endpoint::from_owned(base_url.clone());
            t.auth = genai::resolver::AuthData::from_single("test-key".to_string());
            Ok(t)
        },
    );
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
}

/// One-shot fake provider: accept a connection, read the request, write
/// `response` verbatim, close. Returns the base URL to point genai at.
fn spawn_one_shot_server(response: Vec<u8>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
                .ok();
            let mut buf = [0u8; 65536];
            let mut seen = Vec::new();
            // Read until end-of-headers (request bodies here are tiny and
            // arrive in the same segment on loopback; timeout backstops).
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            sock.write_all(&response).ok();
            let _ = sock.shutdown(std::net::Shutdown::Write);
            // Drain until client-close so a late body segment can't RST the
            // connection before the client has read the response.
            while let Ok(n) = sock.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        }
    });
    format!("http://127.0.0.1:{port}/")
}

/// Drive a streaming chat call and return the first error it surfaces —
/// genai connects lazily, so even connect failures arrive as stream items.
async fn first_stream_error(client: &genai::Client) -> genai::Error {
    let req = genai::chat::ChatRequest::new(vec![genai::chat::ChatMessage::user("hi")]);
    match client.exec_chat_stream("claude-test", req, None).await {
        Err(e) => e,
        Ok(mut resp) => loop {
            match resp.stream.next().await {
                Some(Err(e)) => break e,
                Some(Ok(_)) => continue,
                None => panic!("fake-provider stream ended without an error"),
            }
        },
    }
}

fn http_response(status_line: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Content-length larger than what's sent, then close: the reqwest body
/// error is the reported "error decoding payload" failure mode.
async fn mid_body_cut_error() -> genai::Error {
    let response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 65536\r\n\r\nevent: message_start\ndata: {\"ty"
        .as_bytes()
        .to_vec();
    let url = spawn_one_shot_server(response);
    first_stream_error(&client_for(url)).await
}

fn overloaded_stream_error() -> genai::Error {
    genai::Error::ChatResponse {
        model_iden: genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "claude-test"),
        body: serde_json::json!({"type":"error","error":{"type":"overloaded_error"}}),
    }
}

async fn transport_error() -> genai::Error {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    first_stream_error(&client_for(format!("http://127.0.0.1:{port}/"))).await
}

async fn set_executing(pool: &sqlx::SqlitePool, id: &str) {
    db::transition_agent_status(pool, id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
}

#[tokio::test]
async fn transport_failure_enters_reconnecting_and_retries() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState::default();

    let out = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        transport_error().await,
        &mut state,
        &mut irx,
    )
    .await
    .unwrap();

    assert!(out.is_none(), "transport failure must signal retry");
    assert!(state.entered_reconnecting);
    assert_eq!(state.attempt, 1);
    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Reconnecting);
    let mut saw = false;
    while let Ok(ev) = rx.try_recv() {
        if let SystemEvent::AgentStatusChanged { ref id, ref status } = ev {
            if id == &agent.id && status == "reconnecting" {
                saw = true;
            }
        }
    }
    assert!(saw, "AgentStatusChanged{{reconnecting}} must fire");
}

#[tokio::test]
async fn connect_failures_stop_after_three_retries() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState {
        attempt: MAX_AUTOMATIC_RETRIES,
        ..Default::default()
    };
    let out = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        transport_error().await,
        &mut state,
        &mut irx,
    )
    .await;
    assert!(matches!(out, Err(ExecutorError::Llm(_))));
}

#[tokio::test]
async fn billed_transport_failures_are_bounded() {
    // Deterministic mid-body killers (proxy write timeout) re-bill every
    // retry: once over budget the failure must surface, not loop forever.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState {
        attempt: MAX_AUTOMATIC_RETRIES,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        transport_error().await,
        &mut state,
        &mut irx,
    )
    .await;
    assert!(
        matches!(res, Err(ExecutorError::Llm(_))),
        "over-budget billed-transport failure must surface the LLM error"
    );
}

#[tokio::test]
async fn post_connect_transport_is_billed_even_without_progress() {
    // A first-byte/mid-body killer bills input tokens with zero streamed
    // content; only connect-phase failures are provably free to retry.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState {
        attempt: MAX_AUTOMATIC_RETRIES,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        mid_body_cut_error().await,
        &mut state,
        &mut irx,
    )
    .await;
    assert!(
        matches!(res, Err(ExecutorError::Llm(_))),
        "post-connect transport failure must consume the billed budget"
    );
}

#[tokio::test]
async fn server_budget_exhaustion_becomes_fatal() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState {
        attempt: MAX_AUTOMATIC_RETRIES,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        overloaded_stream_error(),
        &mut state,
        &mut irx,
    )
    .await;
    assert!(
        matches!(res, Err(ExecutorError::Llm(_))),
        "exhausted server budget must surface the LLM error"
    );
}

#[tokio::test]
async fn authentication_errors_halt_without_reconnecting() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState::default();
    let err = genai::Error::RequiresApiKey {
        model_iden: genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "claude-test"),
    };
    let res = llm_failure_backoff(&pool, &tx, &agent.id, err, &mut state, &mut irx).await;
    assert!(
        matches!(res, Err(saturn::executor::ExecutorError::Llm(_))),
        "{res:?}"
    );
    assert!(!state.entered_reconnecting);
    assert_eq!(state.attempt, 0);
    assert_eq!(
        db::get_agent(&pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Executing
    );
}

#[tokio::test]
async fn latched_interrupt_short_circuits_backoff_wait() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    itx.send(Some(InterruptCause::OperatorStop)).unwrap();
    // Consume the change notification: the latched-value check must catch it.
    irx.borrow_and_update();
    let mut state = RetryState {
        // A huge attempt would mean a ~60s sleep if the latch check regressed.
        attempt: 16,
        ..Default::default()
    };

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        llm_failure_backoff(
            &pool,
            &tx,
            &agent.id,
            transport_error().await,
            &mut state,
            &mut irx,
        ),
    )
    .await
    .expect("latched interrupt must not wait out the backoff")
    .unwrap();
    assert_eq!(out, Some(InterruptCause::OperatorStop));
}

#[tokio::test]
async fn live_interrupt_during_backoff_sleep_wakes_immediately() {
    // Interrupt lands WHILE the backoff sleep is pending (the `changed()`
    // select arm, not the pre-sleep latch). The signal fires microseconds
    // in; the 50ms jitter floor guarantees the sleep is still pending.
    // (No paused clock — auto-advance trips sqlx's acquire timeout.)
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    let err = transport_error().await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (itx, irx) = watch::channel::<Option<InterruptCause>>(None);

    let agent_id = agent.id.clone();
    let handle = tokio::spawn(async move {
        let mut state = RetryState {
            attempt: 0,
            ..Default::default()
        };
        let mut irx = irx;
        llm_failure_backoff(&pool, &tx, &agent_id, err, &mut state, &mut irx).await
    });

    // Let the backoff register its sleep + watch before signaling.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    itx.send(Some(InterruptCause::OperatorStop)).unwrap();

    let out = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("interrupt must beat the up-to-60s backoff sleep")
        .unwrap()
        .unwrap();
    assert_eq!(out, Some(InterruptCause::OperatorStop));
}

#[tokio::test]
async fn exit_reconnecting_restores_executing_and_emits() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    enter_reconnecting(&pool, &tx, &agent.id).await;
    exit_reconnecting(&pool, &tx, &agent.id).await;

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Executing);
    let statuses: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|ev| match ev {
            SystemEvent::AgentStatusChanged { id, status } if id == agent.id => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(statuses, ["reconnecting", "executing"]);
}

#[tokio::test]
async fn reconnecting_agent_can_be_halted_into_errored() {
    // Turn dies out of a backoff (fatal/budget): the halt path must cover
    // the Reconnecting status too, or the agent strands mid-turn forever.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    enter_reconnecting(&pool, &tx, &agent.id).await;

    let ok = saturn::dispatcher::halt_agent_on_llm_error(&pool, &tx, &agent.id, "boom").await;
    assert!(ok);
    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Errored);
}

#[tokio::test]
async fn turn_end_to_idle_covers_both_mid_turn_statuses() {
    let pool = crate::common::test_pool().await;

    let executing = crate::common::create_test_agent(&pool, "a", None).await;
    set_executing(&pool, &executing.id).await;
    assert!(db::transition_turn_end_to_idle(&pool, &executing.id)
        .await
        .unwrap());

    let reconnecting = crate::common::create_test_agent(&pool, "b", None).await;
    set_executing(&pool, &reconnecting.id).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    enter_reconnecting(&pool, &tx, &reconnecting.id).await;
    assert!(db::transition_turn_end_to_idle(&pool, &reconnecting.id)
        .await
        .unwrap());

    let terminated = crate::common::create_test_agent(&pool, "c", None).await;
    db::transition_agent_status(
        &pool,
        &terminated.id,
        AgentStatus::Idle,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();
    assert!(
        !db::transition_turn_end_to_idle(&pool, &terminated.id)
            .await
            .unwrap(),
        "terminated agents must not be revived by turn-end"
    );

    for id in [&executing.id, &reconnecting.id] {
        let row = db::get_agent(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.status, AgentStatus::Idle);
    }
}

#[tokio::test]
async fn boot_reset_covers_reconnecting_agents() {
    // Process death mid-backoff must not strand agents in 'reconnecting'.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    enter_reconnecting(&pool, &tx, &agent.id).await;

    let reset = db::reset_stuck_executing_agents(&pool).await.unwrap();
    assert_eq!(reset, 1);
    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle);
}

#[tokio::test]
async fn concurrency_count_includes_reconnecting() {
    // A reconnecting agent still occupies its dispatch slot — otherwise an
    // outage would let the dispatcher over-dispatch every ready agent.
    let pool = crate::common::test_pool().await;
    let a = crate::common::create_test_agent(&pool, "a", None).await;
    set_executing(&pool, &a.id).await;
    let b = crate::common::create_test_agent(&pool, "b", None).await;
    set_executing(&pool, &b.id).await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    enter_reconnecting(&pool, &tx, &b.id).await;

    assert_eq!(db::count_executing_agents(&pool).await.unwrap(), 2);
}

#[derive(Clone)]
struct ModelSwitchResponder {
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl wiremock::Respond for ModelSwitchResponder {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap().to_string();
        self.seen.lock().unwrap().push(model.clone());
        if model == "old" {
            return wiremock::ResponseTemplate::new(503)
                .set_body_json(serde_json::json!({"error":{"message":"retry me"}}));
        }

        let frame = |delta: serde_json::Value, finish: Option<&str>| {
            serde_json::json!({
                "id": "switch-ok",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            })
        };
        let body = [
            format!(
                "data: {}\n\n",
                frame(serde_json::json!({"role":"assistant"}), None)
            ),
            format!(
                "data: {}\n\n",
                frame(serde_json::json!({"content":"new model answer"}), None)
            ),
            format!("data: {}\n\n", frame(serde_json::json!({}), Some("stop"))),
            format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id": "switch-ok", "object": "chat.completion.chunk",
                    "created": 0, "model": model, "choices": [],
                    "usage": {"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}
                })
            ),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        wiremock::ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

fn switching_executor(
    state: &saturn::api::AppState,
    model: &str,
    endpoint: String,
) -> saturn::executor::ExecutorContext {
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        },
    );
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");
    let sandbox = std::sync::Arc::new(
        saturn::tools::sandbox::SandboxPolicy::from_config(&state.config.tools.sandbox).unwrap(),
    );
    saturn::executor::ExecutorContext {
        pool: state.pool.clone(),
        model: std::sync::Arc::new(state.config.resolve_model(model)),
        reasoning_effort: std::sync::Arc::new("off".into()),
        tools_config: state.config.tools.clone(),
        workspace_config: state.config.workspace.clone(),
        mcp_config: state.config.mcp.clone(),
        limits_config: state.config.limits.clone(),
        skills_config: state.config.skills.clone(),
        api_config: state.config.api.clone(),
        context_config: state.config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: state.config.uploads.dir.clone(),
        events: state.events.clone(),
        sandbox,
        protected_paths: std::sync::Arc::new(
            saturn::tools::protected::ProtectedPaths::from_config(&[]),
        ),
        client,
        resolved_tiers: std::sync::Arc::new(state.tiers.read().unwrap().clone()),
        workspace_dir: None,
        shared_dir: None,
        credential_key: state.credential_key.clone(),
        mcp: state.mcp.clone(),
        interrupt_map: state.interrupt_map.clone(),
        provider_keys: state.provider_keys.clone(),
        models_overrides: state.models_overrides.clone(),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        demos: Default::default(),
        watcher_runtime: state.watcher.clone(),
        github_config: state.config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Default::default(),
    }
}

#[tokio::test]
async fn reconnect_model_change_retries_same_batch_only_on_new_model() {
    use axum::http::Method;
    use saturn::config::ModelConfig;
    use tower::ServiceExt;
    use wiremock::matchers::method;

    let server = wiremock::MockServer::start().await;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    wiremock::Mock::given(method("POST"))
        .respond_with(ModelSwitchResponder { seen: seen.clone() })
        .mount(&server)
        .await;

    let mut config = crate::common::test_config();
    for name in ["old", "new"] {
        config.models.insert(
            name.into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: name.into(),
                endpoint: Some(format!("{}/v1/", server.uri())),
                api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
                byok_provider: None,
            },
        );
    }
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "model-switcher")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "switcher",
        None,
        None,
        None,
        None,
        Some("old"),
        None,
        false,
    )
    .await
    .unwrap();
    let message = crate::common::create_test_message(&state.pool, &agent.id, "answer once").await;
    set_executing(&state.pool, &agent.id).await;

    let (interrupt_tx, interrupt_rx) = watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());
    let first_ctx = switching_executor(&state, "old", format!("{}/v1/", server.uri()));
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupt_rx).await });

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if db::get_agent(&state.pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .status
                == AgentStatus::Reconnecting
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old-model failure must enter reconnecting");

    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"model":"new"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = crate::common::body_json(response).await;
    assert_eq!(body["model"], "new", "PUT reports the selected model");

    tokio::time::timeout(std::time::Duration::from_secs(3), first)
        .await
        .expect("model mutation must cancel the reconnect backoff")
        .unwrap()
        .unwrap();
    assert!(
        !db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed,
        "the interrupted batch must remain queued for the new model"
    );
    assert_eq!(seen.lock().unwrap().as_slice(), ["old"]);

    assert!(db::transition_turn_end_to_idle(&state.pool, &agent.id)
        .await
        .unwrap());
    let updated = db::get_agent(&state.pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    let (_keep, next_interrupt) = watch::channel(None);
    switching_executor(
        &state,
        updated.model.as_deref().unwrap(),
        format!("{}/v1/", server.uri()),
    )
    .execute(updated, next_interrupt)
    .await
    .unwrap();

    assert_eq!(seen.lock().unwrap().as_slice(), ["old", "new"]);
    assert!(
        db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed,
        "the successful new-model attempt consumes the original batch"
    );
    let history = db::get_history_entries(&state.pool, &agent.id, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|entry| entry.to_string().contains("answer once"))
            .count(),
        1,
        "re-dispatch must reuse, not duplicate, the user history row"
    );
    assert!(
        history
            .iter()
            .any(|entry| entry.to_string().contains("new model answer")),
        "the new model's answer must land"
    );
}

#[tokio::test]
async fn errored_agent_model_change_resumes_without_manual_retry() {
    use axum::http::Method;
    use saturn::config::ModelConfig;
    use tower::ServiceExt;

    let mut config = crate::common::test_config();
    for name in ["old", "new"] {
        config.models.insert(
            name.into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: name.into(),
                endpoint: Some("http://127.0.0.1:1/v1/".into()),
                api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
                byok_provider: None,
            },
        );
    }
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "errored-model-switcher")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "errored-switcher",
        None,
        None,
        None,
        None,
        Some("old"),
        None,
        false,
    )
    .await
    .unwrap();
    set_executing(&state.pool, &agent.id).await;
    assert!(
        db::set_agent_errored(&state.pool, &agent.id, "LLM error: old model refused")
            .await
            .unwrap()
    );

    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"model":"new"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = crate::common::body_json(response).await;
    assert_eq!(body["model"], "new");
    assert_eq!(body["status"], "idle");
    assert!(body["error_message"].is_null());

    let stored = db::get_agent(&state.pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, AgentStatus::Idle);
    assert_eq!(stored.model.as_deref(), Some("new"));
    assert!(stored.error_message.is_none());
}

#[derive(Clone)]
struct FinalizationRaceProvider {
    old_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    progress_sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

fn openai_frames(model: &str, text: &str) -> String {
    let frame = |delta: serde_json::Value, finish: Option<&str>| {
        serde_json::json!({
            "id": "race-ok", "object": "chat.completion.chunk", "created": 0,
            "model": model,
            "choices": [{"index":0,"delta":delta,"finish_reason":finish}],
        })
    };
    [
        format!(
            "data: {}\n\n",
            frame(serde_json::json!({"role":"assistant"}), None)
        ),
        format!(
            "data: {}\n\n",
            frame(serde_json::json!({"content":text}), None)
        ),
        format!("data: {}\n\n", frame(serde_json::json!({}), Some("stop"))),
        format!(
            "data: {}\n\n",
            serde_json::json!({
                "id":"race-ok", "object":"chat.completion.chunk", "created":0,
                "model":model, "choices":[],
                "usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}
            })
        ),
        "data: [DONE]\n\n".into(),
    ]
    .concat()
}

async fn finalization_race_provider(
    axum::extract::State(state): axum::extract::State<FinalizationRaceProvider>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::body::Body;
    use axum::response::IntoResponse;

    let bytes = axum::body::to_bytes(request.into_body(), 2_000_000)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let model = body["model"].as_str().unwrap().to_string();
    state.seen.lock().unwrap().push(model.clone());
    if model == "old"
        && state
            .old_requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            == 0
    {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error":{"message":"retry me"}})),
        )
            .into_response();
    }

    let text = if model == "old" {
        state
            .progress_sent
            .store(true, std::sync::atomic::Ordering::SeqCst);
        "stale old answer"
    } else {
        "fresh new answer"
    };
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(openai_frames(&model, text)))
        .unwrap()
}

#[tokio::test]
async fn model_put_linearizes_before_recovered_old_attempt_finalization() {
    use axum::http::Method;
    use saturn::config::ModelConfig;
    use tower::ServiceExt;

    let provider_state = FinalizationRaceProvider {
        old_requests: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        progress_sent: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        seen: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let provider = axum::Router::new()
        .fallback(finalization_race_provider)
        .with_state(provider_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    let provider_task = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

    let mut config = crate::common::test_config();
    for name in ["old", "new"] {
        config.models.insert(
            name.into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: name.into(),
                endpoint: Some(endpoint.clone()),
                api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
                byok_provider: None,
            },
        );
    }
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "finalization-racer-user")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "finalization-racer",
        None,
        None,
        None,
        None,
        Some("old"),
        None,
        false,
    )
    .await
    .unwrap();
    let message = crate::common::create_test_message(&state.pool, &agent.id, "race once").await;
    set_executing(&state.pool, &agent.id).await;
    let (interrupt_tx, interrupt_rx) = watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());
    let first_ctx = switching_executor(&state, "old", endpoint.clone());
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupt_rx).await });

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if db::get_agent(&state.pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .status
                == AgentStatus::Reconnecting
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first old request must enter reconnecting");

    let gate = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id)
        .await
        .unwrap();
    let put_app = app.clone();
    let put_id = agent.id.clone();
    let put = tokio::spawn(async move {
        put_app
            .oneshot(crate::common::json_req(
                Method::PUT,
                &format!("/api/v1/agents/{put_id}"),
                &cookie,
                &serde_json::json!({"model":"new"}),
            ))
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !provider_state
            .progress_sent
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old retry must recover and produce a final response");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if db::get_agent(&state.pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .status
                == AgentStatus::Executing
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real stream progress must restore executing before finalization");

    drop(gate);
    let response = put.await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    tokio::time::timeout(std::time::Duration::from_secs(3), first)
        .await
        .expect("stale old finalization must yield to the model PUT")
        .unwrap()
        .unwrap();
    assert!(
        !db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed,
        "the recovered old attempt must not consume the batch"
    );
    let history = db::get_history_entries(&state.pool, &agent.id, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|entry| entry.to_string().contains("stale old answer")),
        "the old answer must not persist after the accepted model change"
    );

    assert!(db::transition_turn_end_to_idle(&state.pool, &agent.id)
        .await
        .unwrap());
    let updated = db::get_agent(&state.pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    let (_keep, next_interrupt) = watch::channel(None);
    switching_executor(&state, "new", endpoint)
        .execute(updated, next_interrupt)
        .await
        .unwrap();
    assert_eq!(
        provider_state.seen.lock().unwrap().as_slice(),
        ["old", "old", "new"]
    );
    provider_task.abort();
}

#[derive(Clone)]
struct FatalRaceProvider {
    old_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    fatal_started: std::sync::Arc<std::sync::atomic::AtomicBool>,
    release_fatal: std::sync::Arc<tokio::sync::Notify>,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

async fn fatal_race_provider(
    axum::extract::State(state): axum::extract::State<FatalRaceProvider>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let bytes = axum::body::to_bytes(request.into_body(), 2_000_000)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let model = body["model"].as_str().unwrap().to_string();
    state.seen.lock().unwrap().push(model.clone());
    if model == "old" {
        let attempt = state
            .old_requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if attempt < 3 {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error":{"message":"retry me"}})),
            )
                .into_response();
        }
        if attempt == 3 {
            state
                .fatal_started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            state.release_fatal.notified().await;
        }
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"error":{"message":"old fatal"}})),
        )
            .into_response();
    }

    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(openai_frames(
            &model,
            "fresh after stale fatal",
        )))
        .unwrap()
}

#[tokio::test]
async fn accepted_model_put_supersedes_recovered_old_fatal_response() {
    use axum::http::Method;
    use saturn::config::ModelConfig;
    use tower::ServiceExt;

    let provider_state = FatalRaceProvider {
        old_requests: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        fatal_started: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        release_fatal: std::sync::Arc::new(tokio::sync::Notify::new()),
        seen: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let provider = axum::Router::new()
        .fallback(fatal_race_provider)
        .with_state(provider_state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    let provider_task = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

    let mut config = crate::common::test_config();
    for name in ["old", "new"] {
        config.models.insert(
            name.into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: name.into(),
                endpoint: Some(endpoint.clone()),
                api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
                byok_provider: None,
            },
        );
    }
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "fatal-racer-user")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "fatal-racer",
        None,
        None,
        None,
        None,
        Some("old"),
        None,
        false,
    )
    .await
    .unwrap();
    let message = crate::common::create_test_message(&state.pool, &agent.id, "survive fatal").await;
    set_executing(&state.pool, &agent.id).await;
    let (interrupt_tx, interrupt_rx) = watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());
    let first_ctx = switching_executor(&state, "old", endpoint.clone());
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupt_rx).await });

    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while !provider_state
            .fatal_started
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old retry must reach its pending fatal response");
    assert_eq!(
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Reconnecting
    );

    provider_state.release_fatal.notify_one();
    let old_error = tokio::time::timeout(std::time::Duration::from_secs(3), first)
        .await
        .expect("old fatal classification must finish")
        .unwrap()
        .expect_err("old fatal response must reach the deferred terminal boundary");
    let before_put = db::get_history_entries(&state.pool, &agent.id, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert!(
        !before_put
            .iter()
            .any(|entry| entry.to_string().contains("could not be completed")),
        "classification must not publish before the gated terminal boundary"
    );

    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"model":"new"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(
        saturn::dispatcher::finalize_terminal_outcome_with_binding(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
            Some("old"),
            None,
            false,
            &old_error,
        )
        .await
        .is_none(),
        "PUT committed after classification must stale the deferred outcome"
    );
    state.interrupt_map.lock().unwrap().remove(&agent.id);

    assert!(
        !db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert_ne!(
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Errored,
        "the stale old fatal response must not halt the agent"
    );
    let history = db::get_history_entries(&state.pool, &agent.id, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|entry| entry.to_string().contains("old fatal")),
        "the superseded fatal response must not leave a terminal notice"
    );

    assert!(db::transition_turn_end_to_idle(&state.pool, &agent.id)
        .await
        .unwrap());
    let updated = db::get_agent(&state.pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    let (_keep, next_interrupt) = watch::channel(None);
    switching_executor(&state, "new", endpoint)
        .execute(updated, next_interrupt)
        .await
        .unwrap();
    assert_eq!(
        provider_state.seen.lock().unwrap().as_slice(),
        ["old", "old", "old", "old", "new"]
    );
    provider_task.abort();
}

#[tokio::test]
async fn terminal_stop_beats_model_put_and_old_fatal_boundary() {
    use axum::http::Method;
    use saturn::config::ModelConfig;
    use tower::ServiceExt;

    let mut config = crate::common::test_config();
    for name in ["old", "new"] {
        config.models.insert(
            name.into(),
            ModelConfig {
                adapter: "openai".into(),
                model_name: name.into(),
                endpoint: Some("http://127.0.0.1:1/v1/".into()),
                api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
                byok_provider: None,
            },
        );
    }
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "terminal-racer-user")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "terminal-racer",
        None,
        None,
        None,
        None,
        Some("old"),
        None,
        false,
    )
    .await
    .unwrap();
    let message =
        crate::common::create_test_message(&state.pool, &agent.id, "stop this batch").await;
    set_executing(&state.pool, &agent.id).await;
    let (events, _events_rx) = broadcast::channel(32);
    enter_reconnecting(&state.pool, &events, &agent.id).await;

    let (interrupt_tx, mut interrupt_rx) = watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());
    saturn::interrupt::signal(
        &state.interrupt_map,
        &agent.id,
        InterruptCause::OperatorStop,
    );

    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", agent.id),
            &cookie,
            &serde_json::json!({"model":"new"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        saturn::executor::llm_retry::latched_interrupt(&interrupt_rx),
        Some(InterruptCause::OperatorStop),
        "ModelChanged must not replace the terminal stop"
    );

    let fatal_url = spawn_one_shot_server(http_response(
        "400 Bad Request",
        r#"{"error":{"type":"invalid_request_error"}}"#,
    ));
    let fatal = first_stream_error(&client_for(fatal_url)).await;
    let mut retry = RetryState {
        entered_reconnecting: true,
        ..Default::default()
    };
    let outcome = llm_failure_backoff(
        &state.pool,
        &events,
        &agent.id,
        fatal,
        &mut retry,
        &mut interrupt_rx,
    )
    .await
    .unwrap();
    assert_eq!(outcome, Some(InterruptCause::OperatorStop));

    let updated = db::get_agent(&state.pool, &agent.id)
        .await
        .unwrap()
        .unwrap();
    switching_executor(&state, "new", "http://127.0.0.1:1/v1/".into())
        .execute(updated, interrupt_rx)
        .await
        .unwrap();
    assert!(
        db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed,
        "OperatorStop must consume rather than revive the interrupted batch"
    );
    let history = db::get_history_entries(&state.pool, &agent.id, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert!(
        history
            .iter()
            .any(|entry| entry.to_string().contains("Turn stopped by operator")),
        "terminal stop framing must survive the competing model change"
    );
    assert!(
        !history
            .iter()
            .any(|entry| entry.to_string().contains("could not be completed")),
        "the old fatal outcome must not replace the terminal interrupt"
    );
}

fn anthropic_refusal_frames() -> String {
    [
        ("message_start", serde_json::json!({"type":"message_start", "message":{"id":"refusal", "type":"message", "role":"assistant", "model":"claude-test", "content":[], "usage":{"input_tokens":1,"output_tokens":0}}})),
        ("message_delta", serde_json::json!({"type":"message_delta", "delta":{"stop_reason":"refusal"}, "usage":{"output_tokens":0}})),
        ("message_stop", serde_json::json!({"type":"message_stop"})),
    ].into_iter().map(|(event, data)| format!("event: {event}\ndata: {data}\n\n")).collect()
}

#[tokio::test]
async fn transient_failures_get_four_attempts_and_preserve_the_request() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    for failure in [
        "resolve", "400", "401", "503", "parse", "eof", "refusal", "mixed",
    ] {
        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let model = if failure == "refusal" {
            "claude-test"
        } else {
            "gpt-4o"
        };
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let number = count.fetch_add(1, Ordering::SeqCst);
                let kind = if failure == "mixed" {
                    ["503", "429", "503", "eof"][number.min(3)]
                } else {
                    failure
                };
                match kind {
                    "refusal" => ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(anthropic_refusal_frames()),
                    "parse" => ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string("data: {invalid-json\n\n"),
                    "eof" => ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(""),
                    code => ResponseTemplate::new(code.parse::<u16>().unwrap()).set_body_json(
                        serde_json::json!({"error":{"message":"refused"},"echo":"PRIVATE-ERROR-BODY"}),
                    ),
                }
            })
            .mount(&server)
            .await;
        let (_app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let agent = crate::common::create_test_agent(&state.pool, "retry-all", None).await;
        let message =
            crate::common::create_test_message(&state.pool, &agent.id, "preserve this request")
                .await;
        set_executing(&state.pool, &agent.id).await;
        let mut ctx = switching_executor(&state, model, format!("{}/", server.uri()));
        if failure == "resolve" {
            let attempts = attempts.clone();
            let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
                move |_: genai::ServiceTarget| {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err(genai::resolver::Error::Custom("fixture unavailable".into()))
                },
            );
            ctx.client = genai::Client::builder()
                .with_service_target_resolver(resolver)
                .build()
                .unwrap();
        }
        ctx.skills_config.enabled = false;
        ctx.context_config.compact_threshold = 100_000;
        for provider in [
            saturn::provider_keys::ProviderName::OpenAI,
            saturn::provider_keys::ProviderName::Anthropic,
        ] {
            ctx.provider_keys
                .write()
                .unwrap()
                .set(provider, "fixture-key".into());
        }
        let (_sender, receiver) = watch::channel(None);
        let result = ctx.execute(agent.clone(), receiver).await;
        let error = result.expect_err(failure);
        match failure {
            "refusal" => assert!(matches!(error, ExecutorError::Refusal { .. }), "{error:?}"),
            "eof" | "mixed" => assert!(
                matches!(error, ExecutorError::StreamTruncated { attempts: 4 }),
                "{error:?}"
            ),
            _ => assert!(matches!(error, ExecutorError::Llm(_)), "{error:?}"),
        }
        let expected = if matches!(failure, "400" | "401" | "parse") {
            1
        } else {
            4
        };
        assert_eq!(attempts.load(Ordering::SeqCst), expected, "{failure}");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            if failure == "resolve" { 0 } else { expected }
        );
        for request in requests.iter().skip(1) {
            assert_eq!(
                request.body, requests[0].body,
                "{failure}: retry changed prompt/model"
            );
            assert_eq!(
                request.headers.get("authorization"),
                requests[0].headers.get("authorization")
            );
            assert_eq!(
                request.headers.get("x-api-key"),
                requests[0].headers.get("x-api-key")
            );
        }
        assert!(
            !db::get_message(&state.pool, &message.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(!serde_json::to_string(&history)
            .unwrap()
            .contains("PRIVATE-ERROR-BODY"));
    }
}

#[tokio::test]
async fn fourth_provider_attempt_can_complete_without_replaying_a_tool() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let (_app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let target = crate::common::create_test_agent(&state.pool, "recipient", None).await;
    let target_id = target.id.clone();
    Mock::given(method("POST")).respond_with(move |_: &wiremock::Request| {
        let number = count.fetch_add(1, Ordering::SeqCst);
        let body = match number {
            0 => {
                let delta = serde_json::json!({"tool_calls":[{"index":0,"id":"call_once","type":"function","function":{"name":"send_message","arguments":serde_json::json!({"to_agent":target_id,"payload":"one effect only"}).to_string()}}]});
                format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"id":"tool", "object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
                    serde_json::json!({"id":"tool", "object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}))
            },
            1..=3 => return ResponseTemplate::new(503).set_body_json(serde_json::json!({"error":{"message":"retry"}})),
            _ => openai_frames("gpt-4o", "completed after retries"),
        };
        ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(body)
    }).mount(&server).await;
    let agent = crate::common::create_test_agent(&state.pool, "sender", None).await;
    let message =
        crate::common::create_test_message(&state.pool, &agent.id, "send once then answer").await;
    set_executing(&state.pool, &agent.id).await;
    let mut ctx = switching_executor(&state, "gpt-4o", format!("{}/", server.uri()));
    ctx.skills_config.enabled = false;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "fixture-key".into(),
    );
    let (_sender, receiver) = watch::channel(None);
    ctx.execute(agent, receiver).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    let delivered: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE to_agent = ? AND payload = ?")
            .bind(&target.id)
            .bind("one effect only")
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(delivered, 1);
    assert!(
        db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    let requests = server.received_requests().await.unwrap();
    for request in &requests[2..] {
        assert_eq!(request.body, requests[1].body);
    }
}

#[tokio::test]
async fn attachment_read_recovers_at_setup_before_a_single_provider_dispatch() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(openai_frames("gpt-4o", "attachment received")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (_app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let agent = crate::common::create_test_agent(&state.pool, "attachment-retry", None).await;
    let message =
        crate::common::create_test_message(&state.pool, &agent.id, "read the attachment").await;
    let uploads = tempfile::tempdir().unwrap();
    let path = uploads.path().join("delayed.txt");
    sqlx::query("UPDATE messages SET attachments = ? WHERE id = ?")
        .bind(serde_json::json!([path]).to_string())
        .bind(&message.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let mut ctx = switching_executor(&state, "gpt-4o", format!("{}/", server.uri()));
    ctx.uploads_dir = uploads.path().to_string_lossy().into_owned();
    ctx.skills_config.enabled = false;
    ctx.context_config.compact_threshold = 100_000;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "fixture".into(),
    );
    let mut events = ctx.events.subscribe();
    let id = agent.id.clone();
    let restore = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Ok(event) = events.recv().await {
                if matches!(event, SystemEvent::AgentProviderError { id: ref failed_id, retrying: true, .. } if failed_id == &id) {
                    std::fs::write(path, "attachment restored after first read failure").unwrap();
                    return;
                }
            }
            panic!("missing setup retry event");
        }).await.unwrap();
    });
    let (_sender, receiver) = watch::channel(None);
    ctx.execute(agent, receiver).await.unwrap();
    restore.await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains("delayed.txt"),
        "attachment reference missing: {body}"
    );
    use sha2::Digest;
    let digest = hex::encode(sha2::Sha256::digest(
        b"attachment restored after first read failure",
    ));
    assert!(
        body.contains(&digest),
        "request must reference the successfully read attachment bytes"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE message_id = ?")
            .bind(&message.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(
        persisted, 1,
        "setup recovery must not replay message persistence"
    );
    assert!(
        db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

#[tokio::test]
async fn post_turn_summary_exhaustion_surfaces_without_replaying_the_completed_turn() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    for failure in ["503", "refusal"] {
        let server = MockServer::start().await;
        let (turns, summaries) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (turn_count, summary_count) = (turns.clone(), summaries.clone());
        let answer = "x ".repeat(30_000);
        let response_text = answer.clone();
        Mock::given(method("POST")).respond_with(move |request: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            if body["stream"] == true {
                assert_eq!(summary_count.load(Ordering::SeqCst), 0, "summary failure must happen only after the completed turn");
                turn_count.fetch_add(1, Ordering::SeqCst);
                return ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(openai_frames("gpt-4o", &response_text));
            }
            assert_eq!(turn_count.load(Ordering::SeqCst), 1, "no pre/in-turn summary request");
            summary_count.fetch_add(1, Ordering::SeqCst);
            if failure == "refusal" {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id":"refusal", "object":"chat.completion", "model":"gpt-4o",
                    "choices":[{"index":0,"message":{"role":"assistant","content":null},"finish_reason":"refusal"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":0,"total_tokens":1}
                }))
            } else {
                ResponseTemplate::new(503).set_body_json(serde_json::json!({"error":{"message":"fixture"}}))
            }
        }).mount(&server).await;
        let (_app, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let agent = crate::common::create_test_agent(&state.pool, "post-turn-retry", None).await;
        for row in [
            genai::chat::ChatMessage::user("older question"),
            genai::chat::ChatMessage::assistant("older answer"),
        ] {
            db::append_history_message(&state.pool, &agent.id, &row, None, Some("self"))
                .await
                .unwrap();
        }
        let message =
            crate::common::create_test_message(&state.pool, &agent.id, "answer once").await;
        set_executing(&state.pool, &agent.id).await;
        let uploads = tempfile::tempdir().unwrap();
        let mut ctx = switching_executor(&state, "gpt-4o", format!("{}/", server.uri()));
        ctx.uploads_dir = uploads.path().to_string_lossy().into_owned();
        ctx.skills_config.enabled = false;
        ctx.context_config.max_tokens = 1_000_000;
        ctx.context_config.compact_threshold = 20_000;
        ctx.context_config.compact_tail_tokens = 100;
        ctx.provider_keys.write().unwrap().set(
            saturn::provider_keys::ProviderName::OpenAI,
            "fixture".into(),
        );
        let (_sender, receiver) = watch::channel(None);
        let result = ctx.execute(agent.clone(), receiver).await;
        assert_eq!(turns.load(Ordering::SeqCst), 1);
        assert_eq!(
            summaries.load(Ordering::SeqCst),
            4,
            "post-turn summary attempts: {result:?}"
        );
        let error =
            result.expect_err("exhausted post-turn compaction must not silently return success");
        assert!(
            match failure {
                "refusal" => matches!(
                    error,
                    ExecutorError::Compaction(saturn::context::CompactionError::Refusal { .. })
                ),
                _ => matches!(
                    error,
                    ExecutorError::Compaction(saturn::context::CompactionError::Llm(_))
                ),
            },
            "{failure}: {error:?}"
        );
        assert_eq!(turns.load(Ordering::SeqCst), 1);
        assert_eq!(summaries.load(Ordering::SeqCst), 4);
        assert!(
            db::get_message(&state.pool, &message.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        let answers: Vec<_> = history
            .iter()
            .filter(|row| {
                row.role == genai::chat::ChatRole::Assistant
                    && row.content.first_text() == Some(answer.as_str())
            })
            .collect();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].content.first_text(), Some(answer.as_str()));
        assert_eq!(
            saturn::dispatcher::finalize_terminal_outcome_with_binding(
                &state.pool,
                &state.events,
                &state.config.workspace,
                &state.interrupt_map,
                &agent.id,
                agent.model.as_deref(),
                None,
                false,
                &error,
            )
            .await,
            Some(true)
        );
        let halted = db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(halted.status, AgentStatus::Errored);
        let requests = server.received_requests().await.unwrap();
        for request in &requests[2..] {
            assert_eq!(request.body, requests[1].body);
        }
    }
}

#[tokio::test]
async fn exhausted_accepted_batch_database_read_halts_instead_of_resetting_the_budget() {
    let server = wiremock::MockServer::start().await;
    let (_app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let agent = crate::common::create_test_agent(&state.pool, "database-retry", None).await;
    let message =
        crate::common::create_test_message(&state.pool, &agent.id, "do not reclaim forever").await;
    let (claim, receiver) =
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, &agent.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(claim.messages()[0].id, message.id);
    let mut ctx = switching_executor(&state, "gpt-4o", format!("{}/", server.uri()));
    ctx.skills_config.enabled = false;
    ctx.context_config.compact_threshold = 100_000;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "fixture".into(),
    );
    // Persistent failure in the real prompt-setup DB read. History/agent storage
    // remains available so terminal status and queue retention are observable.
    sqlx::query("DROP TABLE settings")
        .execute(&state.pool)
        .await
        .unwrap();
    let error = ctx
        .execute_claimed(agent.clone(), receiver, claim)
        .await
        .unwrap_err();
    assert!(matches!(error, ExecutorError::Database(_)), "{error:?}");
    assert_eq!(
        saturn::dispatcher::finalize_terminal_outcome_with_binding(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
            agent.model.as_deref(),
            None,
            false,
            &error,
        )
        .await,
        Some(true)
    );
    assert_eq!(
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Errored
    );
    assert!(
        !db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert!(
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, &agent.id)
            .await
            .unwrap()
            .is_none(),
        "exhaustion must not reclaim with a fresh retry budget"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "failed setup must not dispatch the provider"
    );
}

#[tokio::test]
async fn interrupted_retry_persists_only_the_current_attempts_partial_reply() {
    use axum::body::{Body, Bytes};
    use std::sync::{Arc, Mutex};

    let failed_text = "discarded text ".repeat(8);
    let failed_reasoning = "discarded reasoning ".repeat(8);
    let current_text = "current text ".repeat(8);
    let current_reasoning = "current reasoning ".repeat(8);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = axum::Router::new().fallback({
        let requests = requests.clone();
        let texts = [failed_text.clone(), current_text.clone()];
        let reasoning = [failed_reasoning.clone(), current_reasoning.clone()];
        move |request: axum::extract::Request| {
            let requests = requests.clone();
            let texts = texts.clone();
            let reasoning = reasoning.clone();
            async move {
                let body = axum::body::to_bytes(request.into_body(), 2_000_000)
                    .await
                    .unwrap();
                let attempt = {
                    let mut requests = requests.lock().unwrap();
                    let attempt = requests.len();
                    requests.push(body);
                    attempt
                };
                assert!(attempt < 2, "the interrupt must prevent another attempt");
                let frame = |delta: serde_json::Value| {
                    format!(
                        "data: {}\n\n",
                        serde_json::json!({
                            "id":"partial", "object":"chat.completion.chunk", "model":"gpt-4o",
                            "choices":[{"index":0,"delta":delta,"finish_reason":null}],
                        })
                    )
                };
                let frames = [
                    frame(serde_json::json!({"role":"assistant"})),
                    frame(serde_json::json!({"content":texts[attempt]})),
                    frame(serde_json::json!({"reasoning_content":reasoning[attempt]})),
                ]
                .concat();
                let body = if attempt == 0 {
                    Body::from(format!("{frames}data: {{\"ty\n\n"))
                } else {
                    let chunks = futures::stream::once(async {
                        Ok::<_, std::convert::Infallible>(Bytes::from(frames))
                    });
                    Body::from_stream(chunks.chain(futures::stream::pending()))
                };
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(body)
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    let provider_task = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

    let (_app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let agent = crate::common::create_test_agent(&state.pool, "partial-retry", None).await;
    let message = crate::common::create_test_message(&state.pool, &agent.id, "answer once").await;
    set_executing(&state.pool, &agent.id).await;
    let mut ctx = switching_executor(&state, "gpt-4o", endpoint);
    ctx.skills_config.enabled = false;
    ctx.context_config.compact_threshold = 100_000;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "fixture-key".into(),
    );
    let mut events = state.events.subscribe();
    let (interrupt_tx, interrupt_rx) = watch::channel(None);
    let running_agent = agent.clone();
    let execution = tokio::spawn(async move { ctx.execute(running_agent, interrupt_rx).await });
    #[derive(Debug, PartialEq)]
    enum ProviderEvent {
        Text(String),
        Reasoning(String),
        Status(String),
        End,
        RetryNotice(String),
    }
    let mut timeline = Vec::new();
    let mut observe = |event: SystemEvent| {
        let current_reasoning_arrived = matches!(
            &event,
            SystemEvent::AgentReasoningChunk { agent_id, content }
                if agent_id == &agent.id && content == &current_reasoning
        );
        let observed = match event {
            SystemEvent::AgentStreamChunk { agent_id, content } if agent_id == agent.id => {
                Some(ProviderEvent::Text(content))
            }
            SystemEvent::AgentReasoningChunk { agent_id, content } if agent_id == agent.id => {
                Some(ProviderEvent::Reasoning(content))
            }
            // Only provider lifecycle states, not unrelated executor cleanup.
            SystemEvent::AgentStatusChanged { id, status }
                if id == agent.id && matches!(status.as_str(), "reconnecting" | "executing") =>
            {
                Some(ProviderEvent::Status(status))
            }
            SystemEvent::AgentStreamEnd { agent_id } if agent_id == agent.id => {
                Some(ProviderEvent::End)
            }
            SystemEvent::AgentProviderError {
                id,
                detail,
                retrying,
            } if id == agent.id => {
                assert!(retrying, "unexpected terminal provider error: {detail}");
                Some(ProviderEvent::RetryNotice(detail))
            }
            _ => None,
        };
        if let Some(observed) = observed {
            timeline.push(observed);
        }
        current_reasoning_arrived
    };
    tokio::time::timeout(crate::common::WAIT_DEADLINE, async {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                    panic!("provider event receiver lagged by {count} events");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("provider event channel closed before interrupt");
                }
            };
            if observe(event) {
                interrupt_tx
                    .send(Some(InterruptCause::PriorityMessage))
                    .unwrap();
                break;
            }
        }
        execution.await.unwrap().unwrap();
    })
    .await
    .expect("the retry must stream real progress and respond to the priority interrupt");
    loop {
        match events.try_recv() {
            Ok(event) => {
                observe(event);
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(count)) => {
                panic!("provider event receiver lagged by {count} events after interrupt");
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                panic!("provider event channel closed after interrupt");
            }
        }
    }
    provider_task.abort();
    assert_eq!(
        timeline,
        [
            ProviderEvent::Text(failed_text.clone()),
            ProviderEvent::Reasoning(failed_reasoning.clone()),
            ProviderEvent::End,
            ProviderEvent::RetryNotice(
                "LLM error: Invalid provider response: EOF while parsing a string at line 1 column 4"
                    .into(),
            ),
            ProviderEvent::Status("reconnecting".into()),
            ProviderEvent::Status("executing".into()),
            ProviderEvent::Text(current_text.clone()),
            ProviderEvent::Reasoning(current_reasoning.clone()),
            ProviderEvent::End,
        ]
    );
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0], requests[1],
            "retry must preserve the provider request"
        );
    }
    let history = db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let replies: Vec<_> = history
        .iter()
        .filter(|row| row.role == genai::chat::ChatRole::Assistant)
        .collect();
    assert_eq!(replies.len(), 1);
    let mut persisted_text = String::new();
    let mut persisted_reasoning = String::new();
    for part in replies[0].content.parts() {
        match part {
            genai::chat::ContentPart::Text(text) => persisted_text.push_str(text),
            genai::chat::ContentPart::ReasoningContent(text) => persisted_reasoning.push_str(text),
            other => panic!("unexpected partial reply part: {other:?}"),
        }
    }
    assert_eq!(persisted_text, current_text);
    assert_eq!(persisted_reasoning, current_reasoning);
    let stored = serde_json::to_string(&history).unwrap();
    assert!(!stored.contains(&failed_text));
    assert!(!stored.contains(&failed_reasoning));
    assert!(
        db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}
