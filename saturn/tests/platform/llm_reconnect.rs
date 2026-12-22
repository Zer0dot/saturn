//! Reconnect-retry coverage: wire-shape classification through a REAL genai
//! client against a raw-TCP fake provider (pins the boxed-error shapes the
//! classifier downcasts), the backoff state machine, and the mid-turn
//! `reconnecting` status plumbing.

use axum::http::StatusCode;
use futures::StreamExt;
use saturn::api::AppState;
use saturn::config::ModelConfig;
use saturn::db::{self, Agent, AgentStatus};
use saturn::events::SystemEvent;
use saturn::executor::llm_retry::{
    enter_reconnecting, exit_reconnecting, llm_failure_backoff, RetryState, MAX_AUTOMATIC_RETRIES,
};
use saturn::executor::{ExecutorContext, ExecutorError};
use saturn::interrupt::InterruptCause;
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, llm_client, openai_chat_sse,
    openai_tool_call, scalar, test_app_with_config_and_state, test_config, test_executor,
    test_pool, wait_until, Api, Reply, WAIT_DEADLINE,
};
use crate::support::{app_as, set_executing};

/// One-shot fake provider: accept a connection, read the request, write
/// `response` verbatim, close. Returns the base URL to point genai at.
fn spawn_one_shot_server(response: Vec<u8>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut sock, _)) = listener.accept() {
            sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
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
async fn first_stream_error(endpoint: &str) -> genai::Error {
    let req = genai::chat::ChatRequest::new(vec![genai::chat::ChatMessage::user("hi")]);
    match llm_client(endpoint)
        .exec_chat_stream("claude-test", req, None)
        .await
    {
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

/// Content-length larger than what's sent, then close: the reqwest body
/// error is the reported "error decoding payload" failure mode.
async fn mid_body_cut_error() -> genai::Error {
    let response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 65536\r\n\r\nevent: message_start\ndata: {\"ty";
    first_stream_error(&spawn_one_shot_server(response.into())).await
}

fn overloaded_stream_error() -> genai::Error {
    genai::Error::ChatResponse {
        model_iden: genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "claude-test"),
        body: json!({"type":"error","error":{"type":"overloaded_error"}}),
    }
}

async fn transport_error() -> genai::Error {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    first_stream_error(&format!("http://127.0.0.1:{port}/")).await
}

async fn executing_agent(pool: &SqlitePool, title: &str) -> Agent {
    let agent = create_test_agent(pool, title, None).await;
    set_executing(pool, &agent.id).await;
    agent
}

async fn reconnecting_agent(pool: &SqlitePool, title: &str) -> Agent {
    let agent = executing_agent(pool, title).await;
    enter_reconnecting(pool, &broadcast::channel(16).0, &agent.id).await;
    agent
}

/// One `llm_failure_backoff` call with no interrupt and a throwaway channel.
async fn backoff(
    pool: &SqlitePool,
    agent: &Agent,
    error: genai::Error,
    state: &mut RetryState,
) -> Result<Option<InterruptCause>, ExecutorError> {
    let events = broadcast::channel(64).0;
    let (_interrupt, mut interrupts) = watch::channel(None);
    llm_failure_backoff(pool, &events, &agent.id, error, state, &mut interrupts).await
}

async fn processed(pool: &SqlitePool, message_id: &str) -> bool {
    let message = db::get_message(pool, message_id).await.unwrap();
    message.expect("message exists").processed
}

/// Every history entry of `agent` serialized, for substring checks.
async fn history_json(pool: &SqlitePool, agent: &str) -> Vec<String> {
    let entries = db::get_history_entries(pool, agent, 20, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    entries.iter().map(Value::to_string).collect()
}

fn mentions(history: &[String], text: &str) -> bool {
    history.iter().any(|entry| entry.contains(text))
}

async fn finalize(
    state: &AppState,
    agent: &Agent,
    model: Option<&str>,
    error: &ExecutorError,
) -> Option<bool> {
    saturn::dispatcher::finalize_terminal_outcome_with_binding(
        &state.pool,
        &state.events,
        &state.config.workspace,
        &state.interrupt_map,
        &agent.id,
        model,
        None,
        false,
        error,
    )
    .await
}

fn executor(state: &AppState, model: &str, endpoint: &str) -> ExecutorContext {
    test_executor(state, &state.config.resolve_model(model), endpoint)
}

/// Executor for the `old`/`new` config models without a stored OpenAI key, so
/// only their `api_key_env` auth can pass the BYOK gate.
fn switch_executor(state: &AppState, model: &str, endpoint: &str) -> ExecutorContext {
    let ctx = executor(state, model, endpoint);
    let mut keys = state.provider_keys.write().unwrap();
    keys.remove(ProviderName::OpenAI);
    ctx
}

/// Executor for a single-turn retry test: skills off, small compaction bar.
fn retry_executor(state: &AppState, model: &str, endpoint: &str) -> ExecutorContext {
    let mut ctx = executor(state, model, endpoint);
    ctx.skills_config.enabled = false;
    ctx.context_config.compact_threshold = 100_000;
    ctx
}

/// App with OpenAI-adapter models `old` and `new` at `endpoint`, a logged-in
/// user, and `title` pinned to `old`.
async fn two_model_app(endpoint: &str, title: &str) -> (Api, AppState, Agent) {
    let mut config = test_config();
    for name in ["old", "new"] {
        let model = ModelConfig {
            adapter: "openai".into(),
            model_name: name.into(),
            endpoint: Some(endpoint.into()),
            api_key_env: Some("MODEL_SWITCH_TEST_KEY".into()),
            byok_provider: None,
        };
        config.models.insert(name.into(), model);
    }
    let (api, state) = app_as(config, &format!("{title}-user")).await;
    let new = db::NewAgent {
        model: Some("old"),
        ..db::NewAgent::new(title)
    };
    let agent = db::create_agent(&state.pool, new).await.unwrap();
    (api, state, agent)
}

async fn put_new_model(api: &Api, agent: &Agent) -> Reply {
    let uri = format!("/api/v1/agents/{}", agent.id);
    api.put(&uri, json!({"model":"new"})).await
}

/// Registers a live interrupt sender for `agent`, as the dispatcher does.
fn register_interrupt(state: &AppState, agent: &Agent) -> watch::Receiver<Option<InterruptCause>> {
    let (sender, receiver) = watch::channel(None);
    let mut interrupts = state.interrupt_map.lock().unwrap();
    interrupts.insert(agent.id.clone(), sender.into());
    receiver
}

async fn wait_for_status(state: &AppState, agent: &Agent, status: AgentStatus, what: &str) {
    wait_until(what, WAIT_DEADLINE, || async {
        agent_row(&state.pool, &agent.id).await.status == status
    })
    .await;
}

/// Ends the interrupted turn and runs the next one on the stored model.
async fn next_turn(state: &AppState, agent: &Agent, endpoint: &str) {
    assert!(db::transition_turn_end_to_idle(&state.pool, &agent.id)
        .await
        .unwrap());
    let updated = agent_row(&state.pool, &agent.id).await;
    let model = updated.model.clone().unwrap();
    let (_keep, interrupts) = watch::channel(None);
    switch_executor(state, &model, endpoint)
        .execute(updated, interrupts)
        .await
        .unwrap();
}

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    endpoint
}

fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn requested_model(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap();
    body["model"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn transport_failure_enters_reconnecting_and_retries() {
    let pool = test_pool().await;
    let agent = executing_agent(&pool, "worker").await;
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    let (_itx, mut irx) = watch::channel(None);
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
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Reconnecting
    );
    assert!(
        drain(&mut rx).iter().any(|ev| matches!(ev,
            SystemEvent::AgentStatusChanged { id, status }
                if *id == agent.id && status == "reconnecting")),
        "AgentStatusChanged{{reconnecting}} must fire"
    );
}

/// Every retryable class surfaces its LLM error once the budget is spent:
/// deterministic mid-body killers re-bill each retry and must not loop.
#[tokio::test]
async fn exhausted_retry_budget_surfaces_the_llm_error() {
    let pool = test_pool().await;
    for (error, executing, why) in [
        (transport_error().await, false, "connect failure"),
        (transport_error().await, true, "billed transport failure"),
        (
            mid_body_cut_error().await,
            true,
            "post-connect transport failure",
        ),
        (overloaded_stream_error(), true, "server overload"),
    ] {
        let agent = create_test_agent(&pool, why, None).await;
        if executing {
            set_executing(&pool, &agent.id).await;
        }
        let mut state = RetryState {
            attempt: MAX_AUTOMATIC_RETRIES,
            ..Default::default()
        };
        let res = backoff(&pool, &agent, error, &mut state).await;
        assert!(matches!(res, Err(ExecutorError::Llm(_))), "{why}: {res:?}");
    }
}

#[tokio::test]
async fn authentication_errors_halt_without_reconnecting() {
    let pool = test_pool().await;
    let agent = executing_agent(&pool, "worker").await;
    let mut state = RetryState::default();
    let err = genai::Error::RequiresApiKey {
        model_iden: genai::ModelIden::new(genai::adapter::AdapterKind::Anthropic, "claude-test"),
    };
    let res = backoff(&pool, &agent, err, &mut state).await;
    assert!(matches!(res, Err(ExecutorError::Llm(_))), "{res:?}");
    assert!(!state.entered_reconnecting);
    assert_eq!(state.attempt, 0);
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Executing
    );
}

#[tokio::test]
async fn latched_interrupt_short_circuits_backoff_wait() {
    let pool = test_pool().await;
    let agent = executing_agent(&pool, "worker").await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (itx, mut irx) = watch::channel(None);
    itx.send(Some(InterruptCause::OperatorStop)).unwrap();
    // Consume the change notification: the latched-value check must catch it.
    irx.borrow_and_update();
    let mut state = RetryState {
        // A huge attempt would mean a ~60s sleep if the latch check regressed.
        attempt: 16,
        ..Default::default()
    };

    let out = tokio::time::timeout(
        Duration::from_secs(5),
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

/// The interrupt lands WHILE the backoff sleep is pending (the `changed()`
/// select arm); the 50ms jitter floor guarantees the sleep is still pending.
/// No paused clock: auto-advance trips sqlx's acquire timeout.
#[tokio::test]
async fn live_interrupt_during_backoff_sleep_wakes_immediately() {
    let pool = test_pool().await;
    let agent = executing_agent(&pool, "worker").await;
    let err = transport_error().await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
    let (itx, mut irx) = watch::channel(None);

    let handle = tokio::spawn(async move {
        let mut state = RetryState::default();
        llm_failure_backoff(&pool, &tx, &agent.id, err, &mut state, &mut irx).await
    });
    // Let the backoff register its sleep + watch before signaling.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    itx.send(Some(InterruptCause::OperatorStop)).unwrap();

    let out = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("interrupt must beat the up-to-60s backoff sleep")
        .unwrap()
        .unwrap();
    assert_eq!(out, Some(InterruptCause::OperatorStop));
}

#[tokio::test]
async fn exit_reconnecting_restores_executing_and_emits() {
    let pool = test_pool().await;
    let agent = executing_agent(&pool, "worker").await;
    let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
    enter_reconnecting(&pool, &tx, &agent.id).await;
    exit_reconnecting(&pool, &tx, &agent.id).await;

    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Executing
    );
    let statuses: Vec<String> = drain(&mut rx)
        .into_iter()
        .filter_map(|ev| match ev {
            SystemEvent::AgentStatusChanged { id, status } if id == agent.id => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(statuses, ["reconnecting", "executing"]);
}

/// A turn dying out of a backoff must halt a reconnecting agent too, or it
/// strands mid-turn forever.
#[tokio::test]
async fn reconnecting_agent_can_be_halted_into_errored() {
    let pool = test_pool().await;
    let agent = reconnecting_agent(&pool, "worker").await;
    let (tx, _rx) = broadcast::channel::<SystemEvent>(16);
    let ok = saturn::dispatcher::halt_agent_on_llm_error(&pool, &tx, &agent.id, "boom").await;
    assert!(ok);
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Errored
    );
}

#[tokio::test]
async fn turn_end_to_idle_covers_both_mid_turn_statuses() {
    let pool = test_pool().await;
    let executing = executing_agent(&pool, "a").await;
    let reconnecting = reconnecting_agent(&pool, "b").await;
    let terminated = create_test_agent(&pool, "c", None).await;
    db::transition_agent_status(
        &pool,
        &terminated.id,
        AgentStatus::Idle,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();

    for agent in [&executing, &reconnecting] {
        let ended = db::transition_turn_end_to_idle(&pool, &agent.id).await;
        assert!(ended.unwrap(), "{}", agent.title);
        assert_eq!(agent_row(&pool, &agent.id).await.status, AgentStatus::Idle);
    }
    assert!(
        !db::transition_turn_end_to_idle(&pool, &terminated.id)
            .await
            .unwrap(),
        "terminated agents must not be revived by turn-end"
    );
}

/// Process death mid-backoff must not strand agents in 'reconnecting'.
#[tokio::test]
async fn boot_reset_covers_reconnecting_agents() {
    let pool = test_pool().await;
    let agent = reconnecting_agent(&pool, "worker").await;
    assert_eq!(db::reset_stuck_executing_agents(&pool).await.unwrap(), 1);
    assert_eq!(agent_row(&pool, &agent.id).await.status, AgentStatus::Idle);
}

/// A reconnecting agent still occupies its dispatch slot — otherwise an
/// outage would let the dispatcher over-dispatch every ready agent.
#[tokio::test]
async fn concurrency_count_includes_reconnecting() {
    let pool = test_pool().await;
    executing_agent(&pool, "a").await;
    reconnecting_agent(&pool, "b").await;
    assert_eq!(db::count_executing_agents(&pool).await.unwrap(), 2);
}

#[tokio::test]
async fn reconnect_model_change_retries_same_batch_only_on_new_model() {
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let model = requested_model(&request.body);
            log.lock().unwrap().push(model.clone());
            if model == "old" {
                return ResponseTemplate::new(503)
                    .set_body_json(json!({"error":{"message":"retry me"}}));
            }
            sse(openai_chat_sse("new model answer", &[]))
        })
        .mount(&server)
        .await;
    let endpoint = format!("{}/v1/", server.uri());
    let (api, state, agent) = two_model_app(&endpoint, "switcher").await;
    let message = create_test_message(&state.pool, &agent.id, "answer once").await;
    set_executing(&state.pool, &agent.id).await;

    let interrupts = register_interrupt(&state, &agent);
    let first_ctx = switch_executor(&state, "old", &endpoint);
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupts).await });
    let what = "old-model failure must enter reconnecting";
    wait_for_status(&state, &agent, AgentStatus::Reconnecting, what).await;

    let body = put_new_model(&api, &agent).await.ok();
    assert_eq!(body["model"], "new", "PUT reports the selected model");
    tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .expect("model mutation must cancel the reconnect backoff")
        .unwrap()
        .unwrap();
    assert!(
        !processed(&state.pool, &message.id).await,
        "the interrupted batch must remain queued for the new model"
    );
    assert_eq!(seen.lock().unwrap().as_slice(), ["old"]);

    next_turn(&state, &agent, &endpoint).await;
    assert_eq!(seen.lock().unwrap().as_slice(), ["old", "new"]);
    assert!(
        processed(&state.pool, &message.id).await,
        "the successful new-model attempt consumes the original batch"
    );
    let history = history_json(&state.pool, &agent.id).await;
    assert_eq!(
        history.iter().filter(|e| e.contains("answer once")).count(),
        1,
        "re-dispatch must reuse, not duplicate, the user history row"
    );
    assert!(
        mentions(&history, "new model answer"),
        "the new model's answer must land"
    );
}

#[tokio::test]
async fn errored_agent_model_change_resumes_without_manual_retry() {
    let (api, state, agent) = two_model_app("http://127.0.0.1:1/v1/", "errored-switcher").await;
    set_executing(&state.pool, &agent.id).await;
    assert!(
        db::set_agent_errored(&state.pool, &agent.id, "LLM error: old model refused")
            .await
            .unwrap()
    );

    let body = put_new_model(&api, &agent).await.ok();
    assert_eq!(body["model"], "new");
    assert_eq!(body["status"], "idle");
    assert!(body["error_message"].is_null());
    let stored = agent_row(&state.pool, &agent.id).await;
    assert_eq!(stored.status, AgentStatus::Idle);
    assert_eq!(stored.model.as_deref(), Some("new"));
    assert!(stored.error_message.is_none());
}

#[tokio::test]
async fn model_put_linearizes_before_recovered_old_attempt_finalization() {
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let progress_sent = Arc::new(AtomicBool::new(false));
    let (log, progress) = (seen.clone(), progress_sent.clone());
    let old_requests = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let model = requested_model(&request.body);
            log.lock().unwrap().push(model.clone());
            if model != "old" {
                return sse(openai_chat_sse("fresh new answer", &[]));
            }
            if old_requests.fetch_add(1, Ordering::SeqCst) == 0 {
                return ResponseTemplate::new(503)
                    .set_body_json(json!({"error":{"message":"retry me"}}));
            }
            progress.store(true, Ordering::SeqCst);
            sse(openai_chat_sse("stale old answer", &[]))
        })
        .mount(&server)
        .await;
    let endpoint = format!("{}/v1/", server.uri());
    let (api, state, agent) = two_model_app(&endpoint, "finalization-racer").await;
    let message = create_test_message(&state.pool, &agent.id, "race once").await;
    set_executing(&state.pool, &agent.id).await;
    let interrupts = register_interrupt(&state, &agent);
    let first_ctx = switch_executor(&state, "old", &endpoint);
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupts).await });
    let what = "first old request must enter reconnecting";
    wait_for_status(&state, &agent, AgentStatus::Reconnecting, what).await;

    let gate = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id)
        .await
        .unwrap();
    let (put_api, put_agent) = (api.clone(), agent.clone());
    let put = tokio::spawn(async move { put_new_model(&put_api, &put_agent).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    wait_until(
        "old retry must recover and produce a final response",
        WAIT_DEADLINE,
        || async { progress_sent.load(Ordering::SeqCst) },
    )
    .await;
    let what = "real stream progress must restore executing before finalization";
    wait_for_status(&state, &agent, AgentStatus::Executing, what).await;

    drop(gate);
    put.await.unwrap().is(StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .expect("stale old finalization must yield to the model PUT")
        .unwrap()
        .unwrap();
    assert!(
        !processed(&state.pool, &message.id).await,
        "the recovered old attempt must not consume the batch"
    );
    assert!(
        !mentions(
            &history_json(&state.pool, &agent.id).await,
            "stale old answer"
        ),
        "the old answer must not persist after the accepted model change"
    );

    next_turn(&state, &agent, &endpoint).await;
    assert_eq!(seen.lock().unwrap().as_slice(), ["old", "old", "new"]);
}

#[derive(Clone)]
struct FatalRaceProvider {
    old_requests: Arc<AtomicUsize>,
    fatal_started: Arc<AtomicBool>,
    release_fatal: Arc<tokio::sync::Notify>,
    seen: Arc<Mutex<Vec<String>>>,
}

/// Old: three 503s, then a 400 held until `release_fatal`; new: a reply.
async fn fatal_race_provider(
    axum::extract::State(state): axum::extract::State<FatalRaceProvider>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let bytes = axum::body::to_bytes(request.into_body(), 2_000_000)
        .await
        .unwrap();
    let model = requested_model(&bytes);
    state.seen.lock().unwrap().push(model.clone());
    if model != "old" {
        let body = openai_chat_sse("fresh after stale fatal", &[]);
        return ([("content-type", "text/event-stream")], body).into_response();
    }
    let attempt = state.old_requests.fetch_add(1, Ordering::SeqCst);
    if attempt < 3 {
        let body = axum::Json(json!({"error":{"message":"retry me"}}));
        return (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
    }
    if attempt == 3 {
        state.fatal_started.store(true, Ordering::SeqCst);
        state.release_fatal.notified().await;
    }
    let body = axum::Json(json!({"error":{"message":"old fatal"}}));
    (StatusCode::BAD_REQUEST, body).into_response()
}

#[tokio::test]
async fn accepted_model_put_supersedes_recovered_old_fatal_response() {
    let provider_state = FatalRaceProvider {
        old_requests: Default::default(),
        fatal_started: Default::default(),
        release_fatal: Default::default(),
        seen: Default::default(),
    };
    let router = axum::Router::new()
        .fallback(fatal_race_provider)
        .with_state(provider_state.clone());
    let endpoint = serve(router).await;
    let (api, state, agent) = two_model_app(&endpoint, "fatal-racer").await;
    let message = create_test_message(&state.pool, &agent.id, "survive fatal").await;
    set_executing(&state.pool, &agent.id).await;
    let interrupts = register_interrupt(&state, &agent);
    let first_ctx = switch_executor(&state, "old", &endpoint);
    let first_agent = agent.clone();
    let first = tokio::spawn(async move { first_ctx.execute(first_agent, interrupts).await });

    wait_until(
        "old retry must reach its pending fatal response",
        Duration::from_secs(30),
        || async { provider_state.fatal_started.load(Ordering::SeqCst) },
    )
    .await;
    assert_eq!(
        agent_row(&state.pool, &agent.id).await.status,
        AgentStatus::Reconnecting
    );

    provider_state.release_fatal.notify_one();
    let old_error = tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .expect("old fatal classification must finish")
        .unwrap()
        .expect_err("old fatal response must reach the deferred terminal boundary");
    assert!(
        !mentions(
            &history_json(&state.pool, &agent.id).await,
            "could not be completed"
        ),
        "classification must not publish before the gated terminal boundary"
    );

    put_new_model(&api, &agent).await.is(StatusCode::OK);
    assert!(
        finalize(&state, &agent, Some("old"), &old_error)
            .await
            .is_none(),
        "PUT committed after classification must stale the deferred outcome"
    );
    state.interrupt_map.lock().unwrap().remove(&agent.id);

    assert!(!processed(&state.pool, &message.id).await);
    assert_ne!(
        agent_row(&state.pool, &agent.id).await.status,
        AgentStatus::Errored,
        "the stale old fatal response must not halt the agent"
    );
    assert!(
        !mentions(&history_json(&state.pool, &agent.id).await, "old fatal"),
        "the superseded fatal response must not leave a terminal notice"
    );

    next_turn(&state, &agent, &endpoint).await;
    assert_eq!(
        provider_state.seen.lock().unwrap().as_slice(),
        ["old", "old", "old", "old", "new"]
    );
}

#[tokio::test]
async fn terminal_stop_beats_model_put_and_old_fatal_boundary() {
    let endpoint = "http://127.0.0.1:1/v1/";
    let (api, state, agent) = two_model_app(endpoint, "terminal-racer").await;
    let message = create_test_message(&state.pool, &agent.id, "stop this batch").await;
    set_executing(&state.pool, &agent.id).await;
    let (events, _events_rx) = broadcast::channel(32);
    enter_reconnecting(&state.pool, &events, &agent.id).await;
    let mut interrupts = register_interrupt(&state, &agent);
    saturn::interrupt::signal(
        &state.interrupt_map,
        &agent.id,
        InterruptCause::OperatorStop,
    );

    put_new_model(&api, &agent).await.is(StatusCode::OK);
    assert_eq!(
        saturn::executor::llm_retry::latched_interrupt(&interrupts),
        Some(InterruptCause::OperatorStop),
        "ModelChanged must not replace the terminal stop"
    );

    let body = r#"{"error":{"type":"invalid_request_error"}}"#;
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let fatal = first_stream_error(&spawn_one_shot_server(response.into_bytes())).await;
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
        &mut interrupts,
    )
    .await
    .unwrap();
    assert_eq!(outcome, Some(InterruptCause::OperatorStop));

    let updated = agent_row(&state.pool, &agent.id).await;
    switch_executor(&state, "new", endpoint)
        .execute(updated, interrupts)
        .await
        .unwrap();
    assert!(
        processed(&state.pool, &message.id).await,
        "OperatorStop must consume rather than revive the interrupted batch"
    );
    let history = history_json(&state.pool, &agent.id).await;
    assert!(
        mentions(&history, "Turn stopped by operator"),
        "terminal stop framing must survive the competing model change"
    );
    assert!(
        !mentions(&history, "could not be completed"),
        "the old fatal outcome must not replace the terminal interrupt"
    );
}

fn anthropic_refusal_frames() -> String {
    crate::common::sse_events(&[
        json!({"type":"message_start", "message":{"id":"refusal", "type":"message", "role":"assistant", "model":"claude-test", "content":[], "usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"message_delta", "delta":{"stop_reason":"refusal"}, "usage":{"output_tokens":0}}),
        json!({"type":"message_stop"}),
    ])
}

/// Transient failures get four attempts with a byte-identical request;
/// 400/401/parse get one; the provider error body is never stored.
#[tokio::test]
async fn transient_failures_get_four_attempts_and_preserve_the_request() {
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
                    "refusal" => sse(anthropic_refusal_frames()),
                    "parse" => sse("data: {invalid-json\n\n".into()),
                    "eof" => sse(String::new()),
                    code => ResponseTemplate::new(code.parse::<u16>().unwrap()).set_body_json(
                        json!({"error":{"message":"refused"},"echo":"PRIVATE-ERROR-BODY"}),
                    ),
                }
            })
            .mount(&server)
            .await;
        let (_app, state) = test_app_with_config_and_state(test_config()).await;
        let agent = executing_agent(&state.pool, "retry-all").await;
        let message = create_test_message(&state.pool, &agent.id, "preserve this request").await;
        let mut ctx = retry_executor(&state, model, &format!("{}/", server.uri()));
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
        let (_sender, receiver) = watch::channel(None);
        let error = ctx
            .execute(agent.clone(), receiver)
            .await
            .expect_err(failure);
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
        let sent = if failure == "resolve" { 0 } else { expected };
        assert_eq!(requests.len(), sent, "{failure}");
        for request in requests.iter().skip(1) {
            assert_eq!(
                request.body, requests[0].body,
                "{failure}: retry changed prompt/model"
            );
            for header in ["authorization", "x-api-key"] {
                assert_eq!(
                    request.headers.get(header),
                    requests[0].headers.get(header),
                    "{failure}: {header}"
                );
            }
        }
        assert!(!processed(&state.pool, &message.id).await, "{failure}");
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(
            !serde_json::to_string(&history)
                .unwrap()
                .contains("PRIVATE-ERROR-BODY"),
            "{failure}"
        );
    }
}

#[tokio::test]
async fn fourth_provider_attempt_can_complete_without_replaying_a_tool() {
    let (_app, state) = test_app_with_config_and_state(test_config()).await;
    let target = create_test_agent(&state.pool, "recipient", None).await;
    let args = json!({"to_agent":target.id,"payload":"one effect only"});
    let tool_round = openai_chat_sse(
        "",
        &[openai_tool_call(0, "call_once", "send_message", args)],
    );
    let server = MockServer::start().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    Mock::given(method("POST"))
        .respond_with(
            move |_: &wiremock::Request| match count.fetch_add(1, Ordering::SeqCst) {
                0 => sse(tool_round.clone()),
                1..=3 => {
                    ResponseTemplate::new(503).set_body_json(json!({"error":{"message":"retry"}}))
                }
                _ => sse(openai_chat_sse("completed after retries", &[])),
            },
        )
        .mount(&server)
        .await;
    let agent = executing_agent(&state.pool, "sender").await;
    let message = create_test_message(&state.pool, &agent.id, "send once then answer").await;
    let mut ctx = executor(&state, "gpt-4o", &format!("{}/", server.uri()));
    ctx.skills_config.enabled = false;
    let (_sender, receiver) = watch::channel(None);
    ctx.execute(agent, receiver).await.unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND payload = 'one effect only'";
    assert_eq!(scalar::<i64>(&state.pool, sql, &[&target.id]).await, 1);
    assert!(processed(&state.pool, &message.id).await);
    let requests = server.received_requests().await.unwrap();
    for request in &requests[2..] {
        assert_eq!(request.body, requests[1].body);
    }
}

#[tokio::test]
async fn attachment_read_recovers_at_setup_before_a_single_provider_dispatch() {
    let server = crate::common::mock_llm(vec![openai_chat_sse("attachment received", &[])]).await;
    let (_app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "attachment-retry", None).await;
    let message = create_test_message(&state.pool, &agent.id, "read the attachment").await;
    let uploads = tempfile::tempdir().unwrap();
    let path = uploads.path().join("delayed.txt");
    let attachments = json!([path]).to_string();
    let sql = "UPDATE messages SET attachments = ? WHERE id = ?";
    exec(&state.pool, sql, &[&attachments, &message.id]).await;
    let mut ctx = retry_executor(&state, "gpt-4o", &format!("{}/", server.uri()));
    ctx.uploads_dir = uploads.path().to_string_lossy().into_owned();
    let mut events = ctx.events.subscribe();
    let id = agent.id.clone();
    let restore = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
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
    let sql = "SELECT COUNT(*) FROM agent_history WHERE message_id = ?";
    assert_eq!(
        scalar::<i64>(&state.pool, sql, &[&message.id]).await,
        1,
        "setup recovery must not replay message persistence"
    );
    assert!(processed(&state.pool, &message.id).await);
}

#[tokio::test]
async fn post_turn_summary_exhaustion_surfaces_without_replaying_the_completed_turn() {
    use saturn::context::CompactionError;
    for failure in ["503", "refusal"] {
        let server = MockServer::start().await;
        let (turns, summaries) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (turn_count, summary_count) = (turns.clone(), summaries.clone());
        let answer = "x ".repeat(30_000);
        let response_text = answer.clone();
        Mock::given(method("POST")).respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["stream"] == true {
                assert_eq!(summary_count.load(Ordering::SeqCst), 0, "summary failure must happen only after the completed turn");
                turn_count.fetch_add(1, Ordering::SeqCst);
                return sse(openai_chat_sse(&response_text, &[]));
            }
            assert_eq!(turn_count.load(Ordering::SeqCst), 1, "no pre/in-turn summary request");
            summary_count.fetch_add(1, Ordering::SeqCst);
            if failure == "refusal" {
                ResponseTemplate::new(200).set_body_json(json!({
                    "id":"refusal", "object":"chat.completion", "model":"gpt-4o",
                    "choices":[{"index":0,"message":{"role":"assistant","content":null},"finish_reason":"refusal"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":0,"total_tokens":1}
                }))
            } else {
                ResponseTemplate::new(503).set_body_json(json!({"error":{"message":"fixture"}}))
            }
        }).mount(&server).await;
        let (_app, state) = test_app_with_config_and_state(test_config()).await;
        let agent = create_test_agent(&state.pool, "post-turn-retry", None).await;
        for row in [
            genai::chat::ChatMessage::user("older question"),
            genai::chat::ChatMessage::assistant("older answer"),
        ] {
            db::append_history_message(&state.pool, &agent.id, &row, None, Some("self"))
                .await
                .unwrap();
        }
        let message = create_test_message(&state.pool, &agent.id, "answer once").await;
        set_executing(&state.pool, &agent.id).await;
        let uploads = tempfile::tempdir().unwrap();
        let mut ctx = executor(&state, "gpt-4o", &format!("{}/", server.uri()));
        ctx.uploads_dir = uploads.path().to_string_lossy().into_owned();
        ctx.skills_config.enabled = false;
        ctx.context_config.max_tokens = 1_000_000;
        ctx.context_config.compact_threshold = 20_000;
        ctx.context_config.compact_tail_tokens = 100;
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
                    ExecutorError::Compaction(CompactionError::Refusal { .. })
                ),
                _ => matches!(error, ExecutorError::Compaction(CompactionError::Llm(_))),
            },
            "{failure}: {error:?}"
        );
        assert!(processed(&state.pool, &message.id).await);
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        let answers = history.iter().filter(|row| {
            row.role == genai::chat::ChatRole::Assistant
                && row.content.first_text() == Some(answer.as_str())
        });
        assert_eq!(answers.count(), 1, "{failure}");
        let halted = finalize(&state, &agent, agent.model.as_deref(), &error).await;
        assert_eq!(halted, Some(true));
        assert_eq!(
            agent_row(&state.pool, &agent.id).await.status,
            AgentStatus::Errored
        );
        let requests = server.received_requests().await.unwrap();
        for request in &requests[2..] {
            assert_eq!(request.body, requests[1].body);
        }
    }
}

#[tokio::test]
async fn exhausted_accepted_batch_database_read_halts_instead_of_resetting_the_budget() {
    let server = MockServer::start().await;
    let (_app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "database-retry", None).await;
    let message = create_test_message(&state.pool, &agent.id, "do not reclaim forever").await;
    let (claim, receiver) =
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, &agent.id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(claim.messages()[0].id, message.id);
    let ctx = retry_executor(&state, "gpt-4o", &format!("{}/", server.uri()));
    // Persistent failure in the real prompt-setup DB read. History/agent storage
    // remains available so terminal status and queue retention are observable.
    exec(&state.pool, "DROP TABLE settings", &[]).await;
    let error = ctx
        .execute_claimed(agent.clone(), receiver, claim)
        .await
        .unwrap_err();
    assert!(matches!(error, ExecutorError::Database(_)), "{error:?}");
    let halted = finalize(&state, &agent, agent.model.as_deref(), &error).await;
    assert_eq!(halted, Some(true));
    assert_eq!(
        agent_row(&state.pool, &agent.id).await.status,
        AgentStatus::Errored
    );
    assert!(!processed(&state.pool, &message.id).await);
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
                    requests.push(body);
                    requests.len() - 1
                };
                assert!(attempt < 2, "the interrupt must prevent another attempt");
                let frame = |delta: Value| {
                    let chunk = json!({
                        "id":"partial", "object":"chat.completion.chunk", "model":"gpt-4o",
                        "choices":[{"index":0,"delta":delta,"finish_reason":null}],
                    });
                    format!("data: {chunk}\n\n")
                };
                let frames = [
                    frame(json!({"role":"assistant"})),
                    frame(json!({"content":texts[attempt]})),
                    frame(json!({"reasoning_content":reasoning[attempt]})),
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
    let endpoint = serve(provider).await;

    let (_app, state) = test_app_with_config_and_state(test_config()).await;
    let agent = executing_agent(&state.pool, "partial-retry").await;
    let message = create_test_message(&state.pool, &agent.id, "answer once").await;
    let ctx = retry_executor(&state, "gpt-4o", &endpoint);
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
        timeline.extend(observed);
        current_reasoning_arrived
    };
    tokio::time::timeout(WAIT_DEADLINE, async {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(e) => panic!("provider event receiver failed before interrupt: {e}"),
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
    for event in drain(&mut events) {
        observe(event);
    }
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
    assert!(processed(&state.pool, &message.id).await);
}
