//! LLM-call failure classification + reconnect backoff for the turn stream.
//! Connect-phase transport failures (net down — provably nothing billed)
//! retry unbounded; transport failures past the connect and provider-side
//! failures (408/429/5xx, overloaded stream events) get bounded budgets;
//! everything else halts the turn as before.

use crate::db::{self, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::interrupt::InterruptCause;
use rand::Rng;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tracing::warn;

use super::ExecutorError;

/// Retry budget for `Server`-class failures; the next one becomes fatal.
pub const MAX_SERVER_ATTEMPTS: u32 = 5;

/// Records a provider failure as a `system` history row so the user sees why
/// a reply stopped. Retries are otherwise invisible: the partial output has
/// already been flushed to the live preview before the attempt is discarded.
pub async fn note_api_error(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    detail: &str,
    retrying: bool,
) {
    let text = if retrying {
        format!("[Provider error: {detail}. Retrying — the partial reply was discarded.]")
    } else {
        format!("[Provider error: {detail}. The turn could not be completed.]")
    };
    let row = genai::chat::ChatMessage {
        role: genai::chat::ChatRole::System,
        content: genai::chat::MessageContent::from_text(text),
        options: None,
    };
    match db::append_history_message(pool, agent_id, &row, None, Some("system")).await {
        Ok(appended) => {
            super::utilities::emit_history_entry(events_tx, agent_id, &row, "system", &appended)
        }
        Err(e) => warn!(agent_id, error = %e, "failed to persist provider-error notice"),
    }
    events::emit(
        events_tx,
        SystemEvent::AgentProviderError {
            id: agent_id.to_string(),
            detail: detail.to_string(),
            retrying,
        },
    );
}

/// Retry budget for transport failures where the request may have been
/// billed (anything past TCP connect — input tokens count on receipt): a
/// deterministic mid-body/first-byte killer must not burn tokens forever.
/// Pure connect-phase failures (provably nothing sent) stay unbounded.
pub const MAX_BILLED_TRANSPORT_ATTEMPTS: u32 = 10;

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_CAP_MS: u64 = 60_000;
const BACKOFF_FLOOR_MS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmRetryClass {
    /// Network-layer failure — retry forever; the retried call is the probe.
    Transport,
    /// Provider-side failure (429/5xx/529, overload events) — bounded retry.
    Server,
    /// Auth/request/parse failure — retrying can never succeed.
    Fatal,
}

/// Full-jitter backoff: uniform in [floor, min(cap, base * 2^attempt)].
/// Jitter decorrelates 100+ agents that all fail (and recover) in the same
/// instant — deterministic backoff would stampede the provider on recovery.
pub fn backoff_delay(attempt: u32) -> Duration {
    let ceiling = BACKOFF_CAP_MS.min(BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(16)));
    Duration::from_millis(
        rand::thread_rng().gen_range(BACKOFF_FLOOR_MS..=ceiling.max(BACKOFF_FLOOR_MS)),
    )
}

/// Classify by error source chain, never by message string — genai boxes the
/// transport error (connect refused, cut mid-body) inside `WebStream` because
/// its streams connect lazily, and boxes non-2xx responses as `HttpError`.
pub fn classify_llm_error(err: &genai::Error) -> LlmRetryClass {
    match err {
        genai::Error::WebModelCall { webc_error, .. }
        | genai::Error::WebAdapterCall { webc_error, .. } => classify_webc(webc_error),
        genai::Error::WebStream { error, .. } => classify_boxed(error.as_ref()),
        genai::Error::HttpError { status, .. } => classify_status(status.as_u16()),
        genai::Error::ChatResponse { body, .. } => classify_stream_error_body(body),
        // A connection cut mid-SSE-event flushes the truncated tail as data,
        // surfacing as a parse error — bounded retry, not fatal.
        genai::Error::StreamParse { .. } => LlmRetryClass::Server,
        _ => LlmRetryClass::Fatal,
    }
}

/// True for events proving the provider actually responded. genai's
/// `Start` is synthetic — emitted on first poll BEFORE any I/O — so it
/// must not count as progress (it would exit `reconnecting` prematurely).
pub fn is_stream_progress(ev: &genai::chat::ChatStreamEvent) -> bool {
    !matches!(ev, genai::chat::ChatStreamEvent::Start)
}

fn classify_webc(err: &genai::webc::Error) -> LlmRetryClass {
    match err {
        genai::webc::Error::Reqwest(e) => classify_reqwest(e),
        genai::webc::Error::ResponseFailedStatus { status, .. } => classify_status(status.as_u16()),
        // Non-JSON 200s (captive portals, LB error pages): bounded retry.
        // Non-streaming calls only — the streaming path never builds these.
        genai::webc::Error::ResponseFailedNotJson { .. }
        | genai::webc::Error::ResponseFailedInvalidJson { .. } => LlmRetryClass::Server,
        _ => LlmRetryClass::Fatal,
    }
}

/// genai is pinned on reqwest 0.13 (saturn's own reqwest is 0.12) — the
/// downcast MUST target `reqwest013::Error` or it silently never matches.
fn classify_boxed(err: &(dyn std::error::Error + Send + Sync + 'static)) -> LlmRetryClass {
    if let Some(e) = err.downcast_ref::<reqwest013::Error>() {
        return classify_reqwest(e);
    }
    if let Some(inner) = err.downcast_ref::<genai::Error>() {
        return classify_llm_error(inner);
    }
    // Unknown stream break (e.g. invalid UTF-8 mid-body): bounded retry.
    LlmRetryClass::Server
}

fn classify_reqwest(err: &reqwest013::Error) -> LlmRetryClass {
    // At this call site every non-builder failure is I/O-shaped (connect,
    // timeout, send, body read); `is_status` never fires (no error_for_status).
    if err.is_builder() || err.is_redirect() || err.is_status() {
        LlmRetryClass::Fatal
    } else {
        LlmRetryClass::Transport
    }
}

fn classify_status(code: u16) -> LlmRetryClass {
    match code {
        408 | 429 | 500..=599 => LlmRetryClass::Server,
        _ => LlmRetryClass::Fatal,
    }
}

/// Mid-stream `event: error` payloads (`{"type":"error","error":{"type":..}}`).
fn classify_stream_error_body(body: &serde_json::Value) -> LlmRetryClass {
    let kind = body
        .get("error")
        .and_then(|e| e.get("type"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    match kind {
        "overloaded_error"
        | "api_error"
        | "internal_server_error"
        | "timeout_error"
        | "rate_limit_error" => LlmRetryClass::Server,
        _ => LlmRetryClass::Fatal,
    }
}

/// Per-round retry state; counters reset each tool round.
#[derive(Default)]
pub struct RetryState {
    pub attempt: u32,
    pub server_attempts: u32,
    /// Transport failures where the request may have been billed (streamed
    /// content, or any failure past the TCP connect) — bounded.
    pub billed_transport_attempts: u32,
    pub entered_reconnecting: bool,
}

/// CAS Executing→Reconnecting + SSE. A lost CAS (raced terminate) skips
/// the event; DB errors degrade to a warn — never kill the turn over it.
pub async fn enter_reconnecting(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
) {
    match db::transition_agent_status(
        pool,
        agent_id,
        db::AgentStatus::Executing,
        db::AgentStatus::Reconnecting,
    )
    .await
    {
        Ok(true) => events::emit(
            events_tx,
            SystemEvent::AgentStatusChanged {
                id: agent_id.to_string(),
                status: "reconnecting".to_string(),
            },
        ),
        Ok(false) => {}
        Err(e) => warn!(agent_id, error = %e, "failed to persist reconnecting status"),
    }
}

/// CAS Reconnecting→Executing + SSE; no-op when terminate won the race.
pub async fn exit_reconnecting(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
) {
    match db::transition_agent_status(
        pool,
        agent_id,
        db::AgentStatus::Reconnecting,
        db::AgentStatus::Executing,
    )
    .await
    {
        Ok(true) => events::emit(
            events_tx,
            SystemEvent::AgentStatusChanged {
                id: agent_id.to_string(),
                status: "executing".to_string(),
            },
        ),
        Ok(false) => {}
        Err(e) => warn!(agent_id, error = %e, "failed to restore executing status"),
    }
}

/// True when the failure happened before the TCP connect completed (refused,
/// unreachable, DNS, connect timeout) — the one transport shape where the
/// request provably never reached the provider, so nothing was billed.
fn is_connect_failure(err: &genai::Error) -> bool {
    let reqwest_err = match err {
        genai::Error::WebModelCall { webc_error, .. }
        | genai::Error::WebAdapterCall { webc_error, .. } => match webc_error {
            genai::webc::Error::Reqwest(e) => Some(e),
            _ => None,
        },
        genai::Error::WebStream { error, .. } => error.downcast_ref::<reqwest013::Error>(),
        _ => None,
    };
    reqwest_err.is_some_and(|e| e.is_connect())
}

/// Classify a failed LLM call and, when retryable, back off racing the
/// agent's interrupt channel. `saw_progress` = this attempt streamed real
/// content before failing. `Ok(None)` = retry now; `Ok(Some(cause))` =
/// interrupted during the wait; `Err` = fatal or retry budget exhausted.
pub async fn llm_failure_backoff(
    pool: &SqlitePool,
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    err: genai::Error,
    saw_progress: bool,
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
) -> Result<Option<InterruptCause>, ExecutorError> {
    // Every provider failure is user-visible, retried or not — a silent retry
    // reads as the model stopping mid-sentence.
    macro_rules! give_up {
        () => {{
            note_api_error(pool, events_tx, agent_id, &err.to_string(), false).await;
            return Err(ExecutorError::Llm(err));
        }};
    }
    match classify_llm_error(&err) {
        LlmRetryClass::Fatal => give_up!(),
        LlmRetryClass::Server => {
            state.server_attempts += 1;
            if state.server_attempts > MAX_SERVER_ATTEMPTS {
                give_up!();
            }
        }
        LlmRetryClass::Transport => {
            // Anything past the connect MAY have billed the request (input
            // tokens count once received, even with zero streamed output).
            if saw_progress || !is_connect_failure(&err) {
                state.billed_transport_attempts += 1;
                if state.billed_transport_attempts > MAX_BILLED_TRANSPORT_ATTEMPTS {
                    give_up!();
                }
            }
        }
    }
    note_api_error(pool, events_tx, agent_id, &err.to_string(), true).await;
    warn!(
        agent_id,
        attempt = state.attempt,
        error = %err,
        "LLM call failed; retrying after backoff"
    );
    if !state.entered_reconnecting {
        enter_reconnecting(pool, events_tx, agent_id).await;
        state.entered_reconnecting = true;
    }
    Ok(backoff_wait(state, interrupt_rx).await)
}

/// Jittered backoff sleep racing the interrupt channel; `Some(cause)` =
/// interrupted. `wait_for` checks the CURRENT value before waiting, so a
/// latched interrupt and one arriving mid-sleep take the same single path.
pub async fn backoff_wait(
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
) -> Option<InterruptCause> {
    let delay = backoff_delay(state.attempt);
    state.attempt += 1;
    tokio::select! {
        biased;
        res = interrupt_rx.wait_for(|c| c.is_some()) => {
            let cause = (*res.expect("interrupt sender lives for the turn"))
                .expect("wait_for predicate guarantees Some");
            Some(cause)
        }
        _ = tokio::time::sleep(delay) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::adapter::AdapterKind;
    use genai::ModelIden;
    use serde_json::json;

    /// A silent retry reads as the model stopping mid-sentence, so no exit
    /// from the classifier may skip the notice.
    #[test]
    fn every_failure_path_tells_the_user() {
        let src = include_str!("llm_retry.rs");
        let body = src
            .find("pub async fn llm_failure_backoff")
            .map(|i| &src[i..])
            .expect("backoff entry point must exist");
        let end = body.find("\n}\n").unwrap_or(body.len());
        let body = &body[..end];
        // Every `return Err` in the classifier must be the notifying macro.
        assert!(
            !body.contains("return Err(ExecutorError::Llm(err));")
                || body.matches("give_up!").count() >= 3,
            "a bare give-up path would drop the user notice"
        );
        assert!(
            body.contains("note_api_error(pool, events_tx, agent_id, &err.to_string(), true)"),
            "the retrying path must notify too"
        );
    }

    #[tokio::test]
    async fn notice_lands_as_a_system_row_the_fork_cannot_answer_with() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let (tx, _rx) = broadcast::channel::<SystemEvent>(8);

        note_api_error(&pool, &tx, &agent.id, "503 UNAVAILABLE", true).await;

        let rows = db::get_history_entries(&pool, &agent.id, 10, 0, db::HistoryOrder::Asc)
            .await
            .unwrap();
        let last = rows.last().expect("notice row must persist");
        assert_eq!(last["from"], "system", "must not read as the agent's voice");
        let text = last.to_string();
        assert!(text.contains("503 UNAVAILABLE"), "provider detail: {text}");
        assert!(text.contains("Retrying"), "retry framing: {text}");
    }

    fn iden() -> ModelIden {
        ModelIden::new(AdapterKind::Anthropic, "claude-test")
    }

    fn http_error(code: u16) -> genai::Error {
        genai::Error::HttpError {
            status: reqwest013::StatusCode::from_u16(code).unwrap(),
            canonical_reason: String::new(),
            body: String::new(),
        }
    }

    async fn connect_refused() -> reqwest013::Error {
        // Bind-then-drop guarantees a closed port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        reqwest013::get(format!("http://127.0.0.1:{port}/"))
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn connect_refused_is_transport() {
        let e = connect_refused().await;
        assert_eq!(classify_reqwest(&e), LlmRetryClass::Transport);
    }

    #[test]
    fn synthetic_start_is_not_progress() {
        // genai emits Start on first poll before any I/O; counting it as
        // progress would exit `reconnecting` while the network is still dead.
        use genai::chat::ChatStreamEvent;
        assert!(!is_stream_progress(&ChatStreamEvent::Start));
        assert!(is_stream_progress(&ChatStreamEvent::Chunk(
            genai::chat::StreamChunk {
                content: String::new()
            }
        )));
    }

    #[test]
    fn stream_parse_gets_bounded_retry() {
        // A FIN mid-SSE-event flushes a truncated tail that fails to parse.
        let serde_error = serde_json::from_str::<serde_json::Value>("{\"tr").unwrap_err();
        let err = genai::Error::StreamParse {
            model_iden: iden(),
            serde_error,
        };
        assert_eq!(classify_llm_error(&err), LlmRetryClass::Server);
    }

    #[tokio::test]
    async fn boxed_reqwest_in_web_stream_is_transport() {
        // Mirrors genai's lazy-connect path: the reqwest error arrives boxed
        // as the first stream item, wrapped in Error::WebStream.
        let e = connect_refused().await;
        let err = genai::Error::WebStream {
            model_iden: iden(),
            cause: e.to_string(),
            error: Box::new(e),
        };
        assert_eq!(classify_llm_error(&err), LlmRetryClass::Transport);
    }

    #[test]
    fn boxed_http_error_in_web_stream_uses_status_class() {
        // web_stream.rs boxes a genai HttpError for non-2xx stream responses.
        for (code, class) in [
            (429u16, LlmRetryClass::Server),
            (529, LlmRetryClass::Server),
            (500, LlmRetryClass::Server),
            (401, LlmRetryClass::Fatal),
            (400, LlmRetryClass::Fatal),
        ] {
            let err = genai::Error::WebStream {
                model_iden: iden(),
                cause: String::new(),
                error: Box::new(http_error(code)),
            };
            assert_eq!(classify_llm_error(&err), class, "status {code}");
        }
    }

    #[test]
    fn top_level_http_status_classes() {
        assert_eq!(classify_llm_error(&http_error(408)), LlmRetryClass::Server);
        assert_eq!(classify_llm_error(&http_error(529)), LlmRetryClass::Server);
        assert_eq!(classify_llm_error(&http_error(403)), LlmRetryClass::Fatal);
    }

    #[test]
    fn stream_error_events_classify_by_error_type() {
        let overloaded = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"type":"error","error":{"type":"overloaded_error"}}),
        };
        assert_eq!(classify_llm_error(&overloaded), LlmRetryClass::Server);

        let invalid = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"type":"error","error":{"type":"invalid_request_error"}}),
        };
        assert_eq!(classify_llm_error(&invalid), LlmRetryClass::Fatal);
    }

    #[test]
    fn auth_and_input_errors_are_fatal() {
        let err = genai::Error::RequiresApiKey { model_iden: iden() };
        assert_eq!(classify_llm_error(&err), LlmRetryClass::Fatal);
    }

    #[test]
    fn unknown_boxed_stream_break_gets_bounded_retry() {
        let err = genai::Error::WebStream {
            model_iden: iden(),
            cause: "utf8".into(),
            error: Box::new(String::from_utf8(vec![0xff]).unwrap_err()),
        };
        assert_eq!(classify_llm_error(&err), LlmRetryClass::Server);
    }

    #[test]
    fn backoff_delay_is_jittered_and_capped() {
        for attempt in [0u32, 1, 3, 6, 10, 40] {
            let uncapped = 1_000u64.saturating_mul(1u64 << attempt.min(16));
            let ceiling = uncapped.min(60_000);
            for _ in 0..64 {
                let d = backoff_delay(attempt).as_millis() as u64;
                assert!(d >= 50, "floor violated: {d}ms at attempt {attempt}");
                assert!(
                    d <= ceiling.max(50),
                    "cap violated: {d}ms > {ceiling}ms at attempt {attempt}"
                );
            }
        }
        // Regressing to a constant delay would stampede on recovery; 64
        // samples over a 60s range collide with probability ~0.
        let samples: std::collections::HashSet<u64> = (0..64)
            .map(|_| backoff_delay(10).as_millis() as u64)
            .collect();
        assert!(samples.len() > 1, "backoff must actually be jittered");
    }
}
