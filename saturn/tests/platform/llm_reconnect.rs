//! Reconnect-retry coverage: wire-shape classification through a REAL genai
//! client against a raw-TCP fake provider (pins the boxed-error shapes the
//! classifier downcasts), the backoff state machine, and the mid-turn
//! `reconnecting` status plumbing.

use futures::StreamExt;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::executor::llm_retry::{
    classify_llm_error, enter_reconnecting, exit_reconnecting, llm_failure_backoff, LlmRetryClass,
    RetryState, MAX_BILLED_TRANSPORT_ATTEMPTS, MAX_SERVER_ATTEMPTS,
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

#[tokio::test]
async fn connect_refused_classifies_transport() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = client_for(format!("http://127.0.0.1:{port}/"));
    let err = first_stream_error(&client).await;
    assert_eq!(
        classify_llm_error(&err),
        LlmRetryClass::Transport,
        "connect refused must classify Transport, got: {err}"
    );
}

#[tokio::test]
async fn http_429_and_529_classify_server() {
    for status_line in ["429 Too Many Requests", "529 Overloaded"] {
        let url = spawn_one_shot_server(http_response(
            status_line,
            r#"{"error":{"type":"overloaded_error"}}"#,
        ));
        let err = first_stream_error(&client_for(url)).await;
        assert_eq!(
            classify_llm_error(&err),
            LlmRetryClass::Server,
            "{status_line} must classify Server, got: {err}"
        );
    }
}

#[tokio::test]
async fn http_400_classifies_fatal() {
    let url = spawn_one_shot_server(http_response(
        "400 Bad Request",
        r#"{"error":{"type":"invalid_request_error"}}"#,
    ));
    let err = first_stream_error(&client_for(url)).await;
    assert_eq!(
        classify_llm_error(&err),
        LlmRetryClass::Fatal,
        "400 must classify Fatal, got: {err}"
    );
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

#[tokio::test]
async fn connection_cut_mid_body_classifies_transport() {
    let err = mid_body_cut_error().await;
    assert_eq!(
        classify_llm_error(&err),
        LlmRetryClass::Transport,
        "mid-body cut must classify Transport, got: {err}"
    );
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
        false,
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
async fn transport_retries_are_unbounded_past_server_budget() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState {
        // Way past both budgets: a connect-phase failure (provably nothing
        // billed) must retry regardless. attempt 0 keeps the delay under 1s.
        server_attempts: MAX_SERVER_ATTEMPTS + 10,
        billed_transport_attempts: MAX_BILLED_TRANSPORT_ATTEMPTS + 10,
        attempt: 0,
        entered_reconnecting: true,
    };

    let out = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        transport_error().await,
        false,
        &mut state,
        &mut irx,
    )
    .await
    .unwrap();
    assert!(
        out.is_none(),
        "transport class must retry regardless of budget"
    );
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
        billed_transport_attempts: MAX_BILLED_TRANSPORT_ATTEMPTS,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        transport_error().await,
        true,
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
        billed_transport_attempts: MAX_BILLED_TRANSPORT_ATTEMPTS,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        mid_body_cut_error().await,
        false,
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
        server_attempts: MAX_SERVER_ATTEMPTS,
        ..Default::default()
    };

    let res = llm_failure_backoff(
        &pool,
        &tx,
        &agent.id,
        overloaded_stream_error(),
        false,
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
async fn fatal_error_returns_immediately_without_status_change() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
    let mut state = RetryState::default();

    let err = genai::Error::RequiresApiKey {
        model_iden: genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "claude-test"),
    };
    let res = llm_failure_backoff(&pool, &tx, &agent.id, err, false, &mut state, &mut irx).await;
    assert!(matches!(res, Err(ExecutorError::Llm(_))));
    assert!(!state.entered_reconnecting);
    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(
        row.status,
        AgentStatus::Executing,
        "fatal path must not touch status"
    );
    assert!(
        rx.try_recv().is_err(),
        "terminal observables wait for the dispatcher's model-gated halt boundary"
    );
    assert!(
        db::get_history_entries(&pool, &agent.id, 10, 0, db::HistoryOrder::Asc)
            .await
            .unwrap()
            .is_empty(),
        "a model switch must still be able to stale this terminal outcome"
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
            false,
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
            attempt: 16,
            ..Default::default()
        };
        let mut irx = irx;
        llm_failure_backoff(&pool, &tx, &agent_id, err, false, &mut state, &mut irx).await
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
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        demos: Default::default(),
        watcher_runtime: state.watcher.clone(),
        github_config: state.config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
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
        if attempt == 0 {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error":{"message":"retry me"}})),
            )
                .into_response();
        }
        state
            .fatal_started
            .store(true, std::sync::atomic::Ordering::SeqCst);
        state.release_fatal.notified().await;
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

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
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
        saturn::dispatcher::finalize_terminal_outcome(
            &state.pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
            Some("old"),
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
        ["old", "old", "new"]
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
        false,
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
