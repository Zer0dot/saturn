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
    // The user still hears about it, in history and as a UI error — but with
    // no reconnect status churn.
    let (mut saw_row, mut saw_toast) = (false, false);
    while let Ok(ev) = rx.try_recv() {
        match ev {
            SystemEvent::AgentHistoryUpdated { .. } => saw_row = true,
            SystemEvent::AgentProviderError { retrying, .. } => {
                assert!(!retrying, "a fatal error is not being retried");
                saw_toast = true;
            }
            other => panic!("fatal path must not emit {other:?}"),
        }
    }
    assert!(saw_row, "fatal path must leave a history trace");
    assert!(saw_toast, "fatal path must raise a UI error");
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
