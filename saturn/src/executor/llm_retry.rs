//! Shared, interruptible retry budget for provider calls and compaction.

use crate::db::{self, SqlitePool};
use crate::events::{self, EventBus, SystemEvent};
use crate::interrupt::InterruptCause;
use crate::prefix::{Notice, NoticeKind};
use rand::Rng;
use std::time::Duration;
use tokio::sync::watch;
use tracing::warn;

use super::ExecutorError;

/// Status/category plus the provider's own error code and message, or a
/// redacted excerpt of an unparseable reply. Never the request payload.
pub fn error_detail(error: &genai::Error) -> String {
    let error = unwrap_stream(error);
    let message = provider_message(error);
    let base = match (error.status(), &message) {
        (Some(status), _) => format!("Provider returned HTTP {}", status.as_u16()),
        (None, Some(_)) => "Provider reported an error".to_string(),
        (None, None) => match response_excerpt(error) {
            Some(excerpt) => format!("{}: {excerpt}", error_category(error)),
            None => error_category(error).to_string(),
        },
    };
    let mut detail = match message {
        Some(message) => format!("{base}: {message}"),
        None => base,
    };
    if matches!(error.status().map(|s| s.as_u16()), Some(401 | 403)) {
        detail.push_str(" (sign in again or update this provider's key)");
    }
    detail
}

/// Whether another attempt could succeed; auth, request and parse failures
/// are permanent.
pub fn is_retryable(error: &genai::Error) -> bool {
    let error = unwrap_stream(error);
    if let Some(status) = error.status() {
        let code = status.as_u16();
        return !(400..500).contains(&code) || matches!(code, 408 | 409 | 425 | 429);
    }
    match error {
        genai::Error::RequiresApiKey { .. }
        | genai::Error::NoAuthResolver { .. }
        | genai::Error::NoAuthData { .. } => false,
        genai::Error::ChatResponse { .. } | genai::Error::StreamResponseNotSse { .. } => {
            provider_message(error).is_none_or(|message| transient_text(&message))
        }
        genai::Error::StreamParse { serde_error, .. } | genai::Error::SerdeJson(serde_error) => {
            match serde_error.classify() {
                serde_json::error::Category::Eof | serde_json::error::Category::Io => true,
                serde_json::error::Category::Syntax => false,
                serde_json::error::Category::Data => {
                    is_provider_text(serde_error) && transient_text(&serde_error.to_string())
                }
            }
        }
        _ => true,
    }
}

/// Whether the provider refused what the request holds, by status alone.
pub(super) fn is_refused(error: &genai::Error) -> bool {
    let status = unwrap_stream(error).status();
    matches!(status.map(|status| status.as_u16()), Some(400 | 413))
}

fn transient_text(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "overloaded",
        "rate_limit",
        "rate limit",
        "server_error",
        "server error",
        "timeout",
        "timed out",
        "unavailable",
        "internal",
        "capacity",
        "try again",
        "temporar",
    ];
    let text = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| text.contains(marker))
}

/// Streamed HTTP failures arrive wrapped; the inner error has the status.
pub(super) fn unwrap_stream(error: &genai::Error) -> &genai::Error {
    match error {
        genai::Error::WebStream { error: inner, .. } => {
            inner.downcast_ref::<genai::Error>().unwrap_or(error)
        }
        _ => error,
    }
}

/// `response.failed` carries the provider's message as a position-less custom
/// serde error; positioned errors come from parsing and may quote the frame.
fn is_provider_text(error: &serde_json::Error) -> bool {
    error.classify() == serde_json::error::Category::Data && error.line() == 0
}

const MAX_PROVIDER_MESSAGE_CHARS: usize = 240;

fn provider_message(error: &genai::Error) -> Option<String> {
    let raw = match error {
        genai::Error::HttpError { body, .. } => serde_json::from_str(body)
            .ok()
            .and_then(|body| json_error_text(&body)),
        genai::Error::ChatResponse { body, .. } => json_error_text(body),
        // A reply that ignored `stream` has a `type`/`message` but no `error`.
        genai::Error::StreamResponseNotSse { body, .. } => {
            serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .filter(|body| body.get("error").is_some())
                .and_then(|body| json_error_text(&body))
        }
        genai::Error::ChatResponseGeneration { response_body, .. } if response_body.is_object() => {
            json_error_text(response_body)
        }
        genai::Error::StreamParse { serde_error, .. } if is_provider_text(serde_error) => {
            Some(serde_error.to_string())
        }
        _ => None,
    }?;
    let clean = one_line(&crate::approval::redact::text(&raw))?;
    Some(match clean.char_indices().nth(MAX_PROVIDER_MESSAGE_CHARS) {
        Some((cut, _)) => format!("{}…", &clean[..cut]),
        None => clean,
    })
}

const MAX_RESPONSE_EXCERPT_CHARS: usize = 300;

/// Secret-masked, single-line text of a reply genai could not parse.
fn response_excerpt(error: &genai::Error) -> Option<String> {
    use crate::approval::redact;
    let raw = match error {
        genai::Error::ChatResponse { body, .. } => redact::result(None, &body.to_string()),
        genai::Error::StreamResponseNotSse { body, .. } => redact::result(None, body),
        genai::Error::ChatResponseGeneration {
            response_body,
            cause,
            ..
        } => match response_body.as_ref() {
            body @ (serde_json::Value::Object(_) | serde_json::Value::Array(_)) => format!(
                "{}; body: {}",
                redact::text(cause),
                redact::result(None, &body.to_string())
            ),
            _ => redact::text(cause),
        },
        genai::Error::StreamParse { serde_error, .. } | genai::Error::SerdeJson(serde_error) => {
            redact::text(&serde_error.to_string())
        }
        genai::Error::NoChatResponse { .. } => "the reply had no content".to_string(),
        _ => return None,
    };
    one_line(&raw).map(|clean| crate::util::truncate(&clean, MAX_RESPONSE_EXCERPT_CHARS))
}

fn one_line(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then_some(line)
}

fn json_error_text(body: &serde_json::Value) -> Option<String> {
    if let Some(text) = body.get("error").and_then(|e| e.as_str()) {
        return Some(text.to_string());
    }
    let error = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    let field = |key: &str| error.get(key).and_then(|v| v.as_str());
    let code = field("code")
        .or_else(|| field("type").filter(|kind| *kind != "error"))
        .filter(|code| !code.is_empty());
    let message = field("message")
        .or_else(|| field("detail"))
        .filter(|m| !m.is_empty());
    match (code, message) {
        (Some(code), Some(message)) => Some(format!("{code}: {message}")),
        (Some(text), None) | (None, Some(text)) => Some(text.to_string()),
        (None, None) => None,
    }
}

fn error_category(error: &genai::Error) -> &'static str {
    match error {
        genai::Error::RequiresApiKey { .. }
        | genai::Error::NoAuthResolver { .. }
        | genai::Error::NoAuthData { .. } => "Provider authentication unavailable",
        genai::Error::ChatResponseGeneration { .. }
        | genai::Error::ChatResponse { .. }
        | genai::Error::NoChatResponse { .. }
        | genai::Error::StreamParse { .. }
        | genai::Error::StreamResponseNotSse { .. }
        | genai::Error::SerdeJson(_) => "Invalid provider response",
        genai::Error::WebStream { .. }
        | genai::Error::WebModelCall { .. }
        | genai::Error::WebAdapterCall { .. } => "Provider connection failed",
        _ => "Provider request failed",
    }
}

/// Automatic retries after the initial attempt.
pub const MAX_AUTOMATIC_RETRIES: u32 = 3;

/// Records a provider failure as a `system` history row + SSE so the user
/// sees why a reply stopped or paused. Callers gate `retrying: true` to one
/// notice per reconnecting episode; give-up notices are unconditional.
/// Stored at once, even during a turn: no provider is ever sent this row.
pub async fn note_api_error(
    pool: &SqlitePool,
    events_tx: &EventBus,
    agent_id: &str,
    detail: &str,
    retrying: bool,
) {
    let text = if retrying {
        format!("[Provider error: {detail}. Retrying — the partial reply was discarded.]")
    } else {
        format!("[Provider error: {detail}. The turn could not be completed.]")
    };
    let row = genai::chat::ChatMessage::system(text);
    let notice = Notice {
        kind: NoticeKind::ProviderError,
        value: Default::default(),
    };
    let meta = db::RowMeta {
        from_label: Some("system"),
        notice: Some(notice),
        ..Default::default()
    };
    match db::append_history_row(pool, agent_id, &row, &[], meta).await {
        Ok(appended) => events_tx.emit_history(agent_id, &row, "system", &appended),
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

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_CAP_MS: u64 = 60_000;
const BACKOFF_FLOOR_MS: u64 = 50;

/// Full-jitter backoff: uniform in [floor, min(cap, base * 2^attempt)].
/// Jitter keeps agents that fail together from stampeding the provider.
pub fn backoff_delay(attempt: u32) -> Duration {
    let ceiling = BACKOFF_CAP_MS.min(BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(16)));
    Duration::from_millis(
        rand::thread_rng().gen_range(BACKOFF_FLOOR_MS..=ceiling.max(BACKOFF_FLOOR_MS)),
    )
}

/// One budget shared by nested recovery paths; successful calls do not refill it.
#[derive(Default)]
pub struct RetryState {
    pub attempt: u32,
    pub entered_reconnecting: bool,
    /// A provider answered since the turn loop last looked.
    pub answered: bool,
}

impl RetryState {
    /// genai's `Start` is synthetic (sent before any I/O), so it is no proof
    /// the provider answered and must not end `reconnecting`.
    pub(super) async fn observe_stream(
        &mut self,
        pool: &SqlitePool,
        events: &EventBus,
        agent_id: &str,
        event: &genai::chat::ChatStreamEvent,
    ) {
        use genai::chat::ChatStreamEvent::{Heartbeat, Start};
        // A refusal can still follow a heartbeat.
        self.answered |= !matches!(event, Start | Heartbeat);
        if !matches!(event, Start) {
            self.progress(pool, events, agent_id).await;
        }
    }

    async fn progress(&mut self, pool: &SqlitePool, events: &EventBus, agent_id: &str) {
        if self.entered_reconnecting {
            exit_reconnecting(pool, events, agent_id).await;
            self.entered_reconnecting = false;
        }
    }
}

/// CAS Executing→Reconnecting + SSE.
pub async fn enter_reconnecting(pool: &SqlitePool, events_tx: &EventBus, agent_id: &str) {
    use db::AgentStatus::{Executing, Reconnecting};
    transition(pool, events_tx, agent_id, Executing, Reconnecting).await;
}

/// CAS Reconnecting→Executing + SSE.
pub async fn exit_reconnecting(pool: &SqlitePool, events_tx: &EventBus, agent_id: &str) {
    use db::AgentStatus::{Executing, Reconnecting};
    transition(pool, events_tx, agent_id, Reconnecting, Executing).await;
}

/// A lost CAS (terminate won the race) emits nothing; a DB error only warns,
/// never killing the turn.
async fn transition(
    pool: &SqlitePool,
    events_tx: &EventBus,
    agent_id: &str,
    from: db::AgentStatus,
    to: db::AgentStatus,
) {
    match db::transition_agent_status(pool, agent_id, from, to.clone()).await {
        Ok(true) => events::emit(events_tx, SystemEvent::status_changed(agent_id, to)),
        Ok(false) => {}
        Err(e) => warn!(agent_id, error = %e, status = to.as_str(), "failed to persist status"),
    }
}

pub fn latched_interrupt(
    interrupt_rx: &watch::Receiver<Option<InterruptCause>>,
) -> Option<InterruptCause> {
    *interrupt_rx.borrow()
}

pub enum RetryError<E> {
    Failed(E),
    Interrupted(InterruptCause),
}

/// Compaction leaves priority latched for the next ordinary turn checkpoint.
#[derive(Clone, Copy)]
pub(crate) enum RetryScope {
    Turn,
    Compaction,
}

impl RetryScope {
    pub(crate) fn interrupt(self, signal: Option<InterruptCause>) -> Option<InterruptCause> {
        match (self, signal) {
            (Self::Compaction, Some(InterruptCause::PriorityMessage)) => None,
            (_, cause) => cause,
        }
    }

    pub(super) async fn wait(
        self,
        rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> InterruptCause {
        rx.wait_for(|signal| self.interrupt(*signal).is_some())
            .await
            .ok()
            .and_then(|value| *value)
            .unwrap_or(InterruptCause::Terminated)
    }
}

pub(crate) async fn retry_operation<T, E, F, Fut>(
    pool: &SqlitePool,
    events: &EventBus,
    agent_id: &str,
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    scope: RetryScope,
    mut operation: F,
) -> Result<T, RetryError<E>>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    loop {
        if let Some(cause) = scope.interrupt(latched_interrupt(interrupt_rx)) {
            return Err(RetryError::Interrupted(cause));
        }
        let result = tokio::select! {
            biased;
            cause = scope.wait(interrupt_rx) => return Err(RetryError::Interrupted(cause)),
            result = operation() => result,
        };
        match result {
            Ok(value) => {
                state.progress(pool, events, agent_id).await;
                return Ok(value);
            }
            Err(error) => {
                match failure_backoff(pool, events, agent_id, error, state, interrupt_rx, scope)
                    .await
                {
                    Ok(None) => {}
                    Ok(Some(cause)) => return Err(RetryError::Interrupted(cause)),
                    Err(error) => return Err(RetryError::Failed(error)),
                }
            }
        }
    }
}

pub async fn llm_failure_backoff(
    pool: &SqlitePool,
    events_tx: &EventBus,
    agent_id: &str,
    err: genai::Error,
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
) -> Result<Option<InterruptCause>, ExecutorError> {
    if let Some(cause) = RetryScope::Turn.interrupt(latched_interrupt(interrupt_rx)) {
        return Ok(Some(cause));
    }
    if !is_retryable(&err) {
        warn!(agent_id, error = %error_detail(&err), "Provider failure will not retry");
        return Err(ExecutorError::Llm(err));
    }
    failure_backoff(
        pool,
        events_tx,
        agent_id,
        ExecutorError::Llm(err),
        state,
        interrupt_rx,
        RetryScope::Turn,
    )
    .await
}

pub(crate) async fn failure_backoff<E: std::fmt::Display>(
    pool: &SqlitePool,
    events_tx: &EventBus,
    agent_id: &str,
    err: E,
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    scope: RetryScope,
) -> Result<Option<InterruptCause>, E> {
    if let Some(cause) = scope.interrupt(latched_interrupt(interrupt_rx)) {
        return Ok(Some(cause));
    }
    if state.attempt >= MAX_AUTOMATIC_RETRIES {
        return Err(err);
    }
    if !state.entered_reconnecting {
        note_api_error(pool, events_tx, agent_id, &err.to_string(), true).await;
        enter_reconnecting(pool, events_tx, agent_id).await;
        state.entered_reconnecting = true;
    }
    warn!(agent_id, attempt = state.attempt, error = %err, "Call failed; retrying after backoff");
    Ok(backoff_wait(state, interrupt_rx, scope).await)
}

/// Jittered backoff sleep racing the interrupt channel; `Some(cause)` =
/// interrupted. `wait_for` checks the CURRENT value before waiting, so a
/// latched interrupt and one arriving mid-sleep take the same single path.
async fn backoff_wait(
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    scope: RetryScope,
) -> Option<InterruptCause> {
    let delay = backoff_delay(state.attempt);
    state.attempt += 1;
    tokio::select! {
        biased;
        cause = scope.wait(interrupt_rx) => Some(cause),
        _ = tokio::time::sleep(delay) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::adapter::AdapterKind;
    use genai::ModelIden;
    use serde_json::json;

    /// An executing agent, its events channel and a fresh retry budget.
    async fn fixture() -> (
        SqlitePool,
        db::Agent,
        EventBus,
        tokio::sync::broadcast::Receiver<SystemEvent>,
        RetryState,
    ) {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "Scribe").await;
        use db::AgentStatus::{Executing, Idle};
        let executing = db::transition_agent_status(&pool, &agent.id, Idle, Executing).await;
        assert!(executing.unwrap());
        let (tx, rx) = EventBus::channel(64);
        (pool, agent, tx, rx, RetryState::default())
    }

    #[tokio::test]
    async fn notice_lands_as_a_system_row_the_fork_cannot_answer_with() {
        let (pool, agent, tx, _rx, _) = fixture().await;
        let tap = crate::test_support::tap(&tx, &agent.id).await;
        note_api_error(&pool, &tx, &agent.id, "503 UNAVAILABLE", true).await;

        let rows = db::get_history_entries(&pool, &agent.id, 10, 0, db::HistoryOrder::Asc)
            .await
            .unwrap();
        let last = rows.last().expect("notice row must persist");
        assert_eq!(last["from"], "system", "must not read as the agent's voice");
        let text = last.to_string();
        assert!(text.contains("503 UNAVAILABLE"), "provider detail: {text}");
        assert!(text.contains("Retrying"), "retry framing: {text}");
        let live = &crate::test_support::queued(&tap)[0];
        assert_eq!(live["type"], "agent_history_updated");
        assert_eq!(live["entry"], *last, "the live row is the stored one");
        let tagged = db::latest_notice(&pool, &agent.id, NoticeKind::ProviderError).await;
        assert!(tagged.unwrap().is_some());
    }

    #[tokio::test]
    async fn retry_loop_posts_one_notice_per_reconnecting_episode() {
        use genai::chat::{ChatStreamEvent, StreamChunk};
        let (pool, agent, tx, mut rx, mut state) = fixture().await;
        let (itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
        for failure in 1..=3 {
            let mut backoff = Box::pin(llm_failure_backoff(
                &pool,
                &tx,
                &agent.id,
                http_error(503),
                &mut state,
                &mut irx,
            ));
            // Interrupt only after the retry has passed its entry check.
            assert!(futures::poll!(&mut backoff).is_pending());
            itx.send(Some(InterruptCause::OperatorStop)).unwrap();
            assert_eq!(backoff.await.unwrap(), Some(InterruptCause::OperatorStop));
            itx.send(None).unwrap();
            irx.borrow_and_update();
            assert_eq!(state.attempt, failure);
            if failure != 2 {
                continue;
            }
            state
                .observe_stream(&pool, &tx, &agent.id, &ChatStreamEvent::Start)
                .await;
            assert!(state.entered_reconnecting && !state.answered);
            assert_eq!(
                db::get_agent_status(&pool, &agent.id).await.unwrap(),
                Some(db::AgentStatus::Reconnecting)
            );
            let chunk = ChatStreamEvent::Chunk(StreamChunk {
                content: "ready".into(),
            });
            state.observe_stream(&pool, &tx, &agent.id, &chunk).await;
            assert!(!state.entered_reconnecting && state.answered);
            assert_eq!(
                db::get_agent_status(&pool, &agent.id).await.unwrap(),
                Some(db::AgentStatus::Executing)
            );
        }

        let rows = db::get_history_entries(&pool, &agent.id, 50, 0, db::HistoryOrder::Asc)
            .await
            .unwrap();
        let notices = rows
            .iter()
            .filter(|r| r.to_string().contains("Provider error"))
            .count();
        assert_eq!(notices, 2, "one notice per episode, not per attempt");

        let (mut sse_notices, mut reconnecting_flips) = (0, 0);
        while let Ok(ev) = rx.try_recv() {
            match ev {
                SystemEvent::AgentProviderError { .. } => sse_notices += 1,
                SystemEvent::AgentStatusChanged { ref status, .. } if status == "reconnecting" => {
                    reconnecting_flips += 1
                }
                _ => {}
            }
        }
        assert_eq!(sse_notices, 2, "toast events must collapse identically");
        assert_eq!(reconnecting_flips, 2, "one status flip per episode");
    }

    /// Collapsing retry notices must not swallow the terminal one.
    #[tokio::test]
    async fn give_up_notice_posts_even_after_a_collapsed_episode() {
        let (pool, agent, tx, _rx, mut state) = fixture().await;
        let (itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
        let signal = itx.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            signal.send(Some(InterruptCause::OperatorStop)).unwrap();
        });
        let first =
            llm_failure_backoff(&pool, &tx, &agent.id, http_error(500), &mut state, &mut irx)
                .await
                .unwrap();
        assert_eq!(first, Some(InterruptCause::OperatorStop));
        wake.await.unwrap();
        itx.send(None).unwrap();
        irx.borrow_and_update();

        state.attempt = MAX_AUTOMATIC_RETRIES;
        let last =
            llm_failure_backoff(&pool, &tx, &agent.id, http_error(500), &mut state, &mut irx).await;
        let error = last.expect_err("budget exhaustion must end the turn");
        assert!(
            crate::dispatcher::finalize_terminal_outcome_with_binding(
                &pool,
                &tx,
                &crate::config::WorkspaceConfig::default(),
                &crate::InterruptMap::default(),
                &agent.id,
                None,
                None,
                false,
                &error,
            )
            .await
            .is_some(),
            "current-model terminal outcome must publish through the dispatcher boundary"
        );

        let texts: Vec<String> =
            db::get_history_entries(&pool, &agent.id, 50, 0, db::HistoryOrder::Asc)
                .await
                .unwrap()
                .iter()
                .map(|r| r.to_string())
                .collect();
        assert_eq!(
            texts.iter().filter(|t| t.contains("Retrying")).count(),
            1,
            "the collapsed episode notices exactly once"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.contains("could not be completed"))
                .count(),
            1,
            "the give-up notice must still land"
        );
    }

    #[tokio::test]
    async fn mixed_errors_share_exactly_three_retries() {
        let (pool, agent, tx, _rx, mut state) = fixture().await;
        let (_itx, mut irx) = watch::channel(None);
        for error in [http_error(429), http_error(503), http_error(500)] {
            assert!(
                llm_failure_backoff(&pool, &tx, &agent.id, error, &mut state, &mut irx)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let error = failure_backoff(
            &pool,
            &tx,
            &agent.id,
            "truncated stream",
            &mut state,
            &mut irx,
            RetryScope::Turn,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "truncated stream");
        assert_eq!(state.attempt, MAX_AUTOMATIC_RETRIES);
    }

    #[tokio::test]
    async fn safe_reads_and_provider_failures_share_one_budget() {
        let (pool, agent, tx, _rx, mut state) = fixture().await;
        let (_itx, mut irx) = watch::channel(None);
        let mut reads = 0;
        let result = retry_operation(
            &pool,
            &tx,
            &agent.id,
            &mut state,
            &mut irx,
            RetryScope::Turn,
            || {
                reads += 1;
                std::future::ready(if reads < 4 {
                    Err(sqlx::Error::PoolTimedOut)
                } else {
                    Ok(42)
                })
            },
        )
        .await;
        assert!(matches!(result, Ok(42)));
        assert_eq!(reads, 4);
        assert_eq!(state.attempt, 3);
        assert!(
            llm_failure_backoff(&pool, &tx, &agent.id, http_error(500), &mut state, &mut irx)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn every_latched_control_prevents_safe_operation_dispatch() {
        let pool = crate::test_support::pool().await;
        let (events, _rx) = EventBus::channel(8);
        for cause in [
            InterruptCause::OperatorStop,
            InterruptCause::Terminated,
            InterruptCause::PriorityMessage,
            InterruptCause::ModelChanged,
        ] {
            let (_tx, mut rx) = watch::channel(Some(cause));
            let mut state = RetryState::default();
            let result = retry_operation(
                &pool,
                &events,
                "unused",
                &mut state,
                &mut rx,
                RetryScope::Turn,
                || async {
                    panic!("latched control dispatched operation");
                    #[allow(unreachable_code)]
                    Ok::<_, sqlx::Error>(())
                },
            )
            .await;
            assert!(matches!(result, Err(RetryError::Interrupted(value)) if value == cause));
            assert_eq!(state.attempt, 0);
        }
    }

    #[test]
    fn provider_error_display_shows_cause_but_never_the_request_payload() {
        let error = genai::Error::ChatResponseGeneration {
            model_iden: iden(),
            request_payload: Box::new(json!({"messages": "PRIVATE-PROMPT"})),
            response_body: Box::new(json!("PRIVATE-REPLY")),
            cause: "PRIVATE-CAUSE".into(),
        };
        assert_eq!(
            ExecutorError::Llm(error).to_string(),
            "LLM error: Invalid provider response: PRIVATE-CAUSE"
        );
        let error = http_error(401);
        assert_eq!(
            error_detail(&error),
            "Provider returned HTTP 401 (sign in again or update this provider's key)"
        );
    }

    #[test]
    fn provider_error_fields_surface_without_the_rest_of_the_body() {
        let error = http_body_error(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"Input too long.","param":"PRIVATE-PROMPT"}}"#,
        );
        assert_eq!(
            error_detail(&error),
            "Provider returned HTTP 400: context_length_exceeded: Input too long."
        );
        let error = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"type":"error","code":"token_expired","message":"Sign in again.","echo":"PRIVATE-PROMPT"}),
        };
        assert_eq!(
            error_detail(&error),
            "Provider reported an error: token_expired: Sign in again."
        );
        let failed = genai::Error::StreamParse {
            model_iden: iden(),
            serde_error: serde::de::Error::custom("Your account cannot use this model."),
        };
        assert_eq!(
            error_detail(&failed),
            "Provider reported an error: Your account cannot use this model."
        );
        let syntax = genai::Error::StreamParse {
            model_iden: iden(),
            serde_error: serde_json::from_str::<serde_json::Value>("{PRIVATE").unwrap_err(),
        };
        assert_eq!(
            error_detail(&syntax),
            "Invalid provider response: key must be a string at line 1 column 2"
        );
        let typed = genai::Error::StreamParse {
            model_iden: iden(),
            serde_error: serde_json::from_str::<u32>("\"PRIVATE\"").unwrap_err(),
        };
        assert!(!is_retryable(&typed));
        let wrapped = genai::Error::WebStream {
            model_iden: iden(),
            cause: String::new(),
            error: Box::new(http_body_error(
                401,
                r#"{"error":{"message":"Token expired"}}"#,
            )),
        };
        assert_eq!(
            error_detail(&wrapped),
            "Provider returned HTTP 401: Token expired (sign in again or update this provider's key)"
        );
        assert!(!is_retryable(&wrapped));
        let long = http_body_error(
            400,
            &json!({"error": {"message": "x".repeat(500)}}).to_string(),
        );
        assert!(error_detail(&long).ends_with('…'));
        assert!(error_detail(&long).chars().count() < 300);
    }

    #[test]
    fn unparseable_replies_surface_a_bounded_redacted_excerpt() {
        let unknown = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"type":"error","detail_code":"upstream_reset"}),
        };
        assert_eq!(
            error_detail(&unknown),
            r#"Invalid provider response: {"type":"error","detail_code":"upstream_reset"}"#
        );
        let generation = genai::Error::ChatResponseGeneration {
            model_iden: iden(),
            request_payload: Box::new(json!({"input": "PRIVATE-PROMPT"})),
            response_body: Box::new(json!({"status":"weird"})),
            cause: "missing field `output`\nat line 1".into(),
        };
        let detail = error_detail(&generation);
        assert_eq!(
            detail,
            r#"Invalid provider response: missing field `output` at line 1; body: {"status":"weird"}"#
        );
        let typed = genai::Error::StreamParse {
            model_iden: iden(),
            serde_error: serde_json::from_str::<u32>("\"abc\"").unwrap_err(),
        };
        assert_eq!(
            error_detail(&typed),
            r#"Invalid provider response: invalid type: string "abc", expected u32 at line 1 column 5"#
        );
        let empty = genai::Error::NoChatResponse { model_iden: iden() };
        assert_eq!(
            error_detail(&empty),
            "Invalid provider response: the reply had no content"
        );

        let long = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"blob": "y ".repeat(1_000)}),
        };
        let detail = error_detail(&long);
        assert!(detail.ends_with('…'), "{detail}");
        assert!(!detail.contains('\n'));
        assert!(detail.chars().count() <= "Invalid provider response: ".len() + 301);

        let leaky = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({
                "headers": {"Authorization": "Bearer abcdefghijklmnopqrstuvwxyz0123"},
                "api_key": "plainsecretvalue123",
                "note": "key sk-abcdefghijklmnopqrstuvwxyz0123 leaked",
            }),
        };
        let detail = error_detail(&leaky);
        assert!(
            detail.starts_with("Invalid provider response: "),
            "{detail}"
        );
        for secret in [
            "abcdefghijklmnopqrstuvwxyz0123",
            "plainsecretvalue123",
            "sk-abcdefghijklmnopqrstuvwxyz0123",
        ] {
            assert!(!detail.contains(secret), "{detail}");
        }
        assert!(!is_retryable(&typed));
    }

    #[test]
    fn a_stream_answered_without_sse_reports_its_body() {
        let not_sse = |body: &str| {
            let error = genai::Error::StreamResponseNotSse {
                status: reqwest013::StatusCode::OK,
                content_type: "text/html".into(),
                body: body.into(),
            };
            genai::Error::WebStream {
                model_iden: iden(),
                cause: error.to_string(),
                error: Box::new(error),
            }
        };
        for (body, detail, retryable) in [
            (
                "<h1>Maintenance</h1>\n\nkey sk-abcdefghijklmnopqrstuvwxyz0123",
                "Invalid provider response: <h1>Maintenance</h1> key <redacted:token>",
                true,
            ),
            (
                r#"{"error":{"code":"model_not_found","message":"No such model"}}"#,
                "Provider reported an error: model_not_found: No such model",
                false,
            ),
            (
                r#"{"error":{"message":"Server overloaded"}}"#,
                "Provider reported an error: Server overloaded",
                true,
            ),
            (
                r#"{"type":"message","content":[]}"#,
                r#"Invalid provider response: {"type":"message","content":[]}"#,
                true,
            ),
        ] {
            let error = not_sse(body);
            assert_eq!(error_detail(&error), detail);
            assert_eq!(is_retryable(&error), retryable, "{body}");
        }
    }

    #[test]
    fn captured_generation_error_message_is_redacted() {
        let error = genai::Error::ChatResponseGeneration {
            model_iden: iden(),
            request_payload: Box::new(json!({"input": "PRIVATE-PROMPT"})),
            response_body: Box::new(json!({"error": {
                "code": "bad_key",
                "message": "Key sk-abcdefghijklmnopqrstuvwxyz0123 was rejected",
            }})),
            cause: "missing field `output`".into(),
        };
        assert_eq!(
            error_detail(&error),
            "Provider reported an error: bad_key: Key <redacted:token> was rejected"
        );
    }

    #[test]
    fn secret_straddling_the_excerpt_cut_is_masked_before_truncation() {
        let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        let error = genai::Error::ChatResponse {
            model_iden: iden(),
            body: json!({"note": format!("{} {secret}", "x".repeat(280))}),
        };
        let detail = error_detail(&error);
        assert!(detail.ends_with('…'), "{detail}");
        assert!(!detail.contains("sk-abc"), "{detail}");
        assert!(detail.contains("<redacted"), "{detail}");
    }

    #[test]
    fn only_failures_an_identical_resend_could_fix_retry() {
        for code in [408, 409, 425, 429, 500, 502, 503, 529] {
            assert!(is_retryable(&http_error(code)), "{code}");
        }
        for code in [400, 401, 403, 404, 422] {
            assert!(!is_retryable(&http_error(code)), "{code}");
        }
        assert!(!is_retryable(&genai::Error::RequiresApiKey {
            model_iden: iden()
        }));
        let stream = |body| genai::Error::ChatResponse {
            model_iden: iden(),
            body,
        };
        assert!(is_retryable(&stream(
            json!({"type":"error","error":{"type":"overloaded_error"}})
        )));
        assert!(is_retryable(&stream(
            json!({"code":"rate_limit_exceeded","message":"Slow down"})
        )));
        assert!(is_retryable(&stream(json!({"unexpected":"shape"}))));
        assert!(!is_retryable(&stream(
            json!({"code":"invalid_prompt","message":"Rejected"})
        )));
        let parse = |input: &str| genai::Error::StreamParse {
            model_iden: iden(),
            serde_error: serde_json::from_str::<serde_json::Value>(input).unwrap_err(),
        };
        assert!(is_retryable(&parse("{\"ty")), "a cut stream is transient");
        assert!(!is_retryable(&parse("{invalid")));
    }

    #[tokio::test]
    async fn non_retryable_failure_gives_up_without_entering_reconnecting() {
        let (pool, agent, tx, _rx, mut state) = fixture().await;
        let (_itx, mut irx) = watch::channel(None);
        let error =
            llm_failure_backoff(&pool, &tx, &agent.id, http_error(401), &mut state, &mut irx)
                .await
                .unwrap_err();
        assert!(matches!(error, ExecutorError::Llm(_)), "{error:?}");
        assert_eq!(state.attempt, 0);
        assert!(!state.entered_reconnecting);
    }

    fn iden() -> ModelIden {
        ModelIden::new(AdapterKind::Anthropic, "claude-test")
    }

    fn http_body_error(code: u16, body: &str) -> genai::Error {
        genai::Error::HttpError {
            status: reqwest013::StatusCode::from_u16(code).unwrap(),
            canonical_reason: String::new(),
            body: body.to_string(),
            headers: Default::default(),
        }
    }

    fn http_error(code: u16) -> genai::Error {
        http_body_error(code, "")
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
