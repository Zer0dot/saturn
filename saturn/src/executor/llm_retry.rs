//! Shared, interruptible retry budget for provider calls and compaction.

use crate::db::{self, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::interrupt::InterruptCause;
use rand::Rng;
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tracing::warn;

use super::ExecutorError;

/// Provider bodies may contain private prompt data and must not reach history/SSE.
pub fn error_detail(error: &genai::Error) -> String {
    if let Some(status) = error.status() {
        return format!("Provider returned HTTP {}", status.as_u16());
    }
    match error {
        genai::Error::RequiresApiKey { .. }
        | genai::Error::NoAuthResolver { .. }
        | genai::Error::NoAuthData { .. } => "Provider authentication unavailable",
        genai::Error::ChatResponseGeneration { .. }
        | genai::Error::ChatResponse { .. }
        | genai::Error::NoChatResponse { .. }
        | genai::Error::StreamParse { .. }
        | genai::Error::SerdeJson(_) => "Invalid provider response",
        genai::Error::WebStream { .. }
        | genai::Error::WebModelCall { .. }
        | genai::Error::WebAdapterCall { .. } => "Provider connection failed",
        _ => "Provider request failed",
    }
    .to_string()
}

/// Automatic retries after the initial attempt.
pub const MAX_AUTOMATIC_RETRIES: u32 = 3;

/// Records a provider failure as a `system` history row + SSE so the user
/// sees why a reply stopped or paused. Callers gate `retrying: true` to one
/// notice per reconnecting episode; give-up notices are unconditional.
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

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_CAP_MS: u64 = 60_000;
const BACKOFF_FLOOR_MS: u64 = 50;

/// Full-jitter backoff: uniform in [floor, min(cap, base * 2^attempt)].
/// Jitter decorrelates 100+ agents that all fail (and recover) in the same
/// instant — deterministic backoff would stampede the provider on recovery.
pub fn backoff_delay(attempt: u32) -> Duration {
    let ceiling = BACKOFF_CAP_MS.min(BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(16)));
    Duration::from_millis(
        rand::thread_rng().gen_range(BACKOFF_FLOOR_MS..=ceiling.max(BACKOFF_FLOOR_MS)),
    )
}

/// True for events proving the provider actually responded. genai's
/// `Start` is synthetic — emitted on first poll BEFORE any I/O — so it
/// must not count as progress (it would exit `reconnecting` prematurely).
pub fn is_stream_progress(ev: &genai::chat::ChatStreamEvent) -> bool {
    !matches!(ev, genai::chat::ChatStreamEvent::Start)
}

/// One budget shared by nested recovery paths; successful calls do not refill it.
#[derive(Default)]
pub struct RetryState {
    pub attempt: u32,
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

    async fn wait(self, rx: &mut watch::Receiver<Option<InterruptCause>>) -> InterruptCause {
        rx.wait_for(|signal| self.interrupt(*signal).is_some())
            .await
            .ok()
            .and_then(|value| *value)
            .unwrap_or(InterruptCause::Terminated)
    }
}

pub(crate) async fn retry_operation<T, E, F, Fut>(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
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
                if state.entered_reconnecting {
                    exit_reconnecting(pool, events, agent_id).await;
                    state.entered_reconnecting = false;
                }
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
    events_tx: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    err: genai::Error,
    _saw_progress: bool,
    state: &mut RetryState,
    interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
) -> Result<Option<InterruptCause>, ExecutorError> {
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
    events_tx: &broadcast::Sender<SystemEvent>,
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

    /// A 500-loop must not append one notice row + SSE per attempt — one
    /// per reconnecting episode, re-armed only by real stream progress.
    /// A live interrupt makes backoff_wait return without sleeping; clearing
    /// it between calls keeps the retry classifier itself under test.
    #[tokio::test]
    async fn retry_loop_posts_one_notice_per_reconnecting_episode() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap();
        // Executing agent so the enter/exit CAS transitions are real.
        db::transition_agent_status(
            &pool,
            &agent.id,
            db::AgentStatus::Idle,
            db::AgentStatus::Executing,
        )
        .await
        .unwrap();
        let (tx, mut rx) = broadcast::channel::<SystemEvent>(64);
        let (itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
        let mut state = RetryState::default();

        for _ in 0..3 {
            let signal = itx.clone();
            let wake = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                signal.send(Some(InterruptCause::OperatorStop)).unwrap();
            });
            let out = llm_failure_backoff(
                &pool,
                &tx,
                &agent.id,
                http_error(503),
                false,
                &mut state,
                &mut irx,
            )
            .await
            .unwrap();
            assert_eq!(out, Some(InterruptCause::OperatorStop));
            wake.await.unwrap();
            itx.send(None).unwrap();
            irx.borrow_and_update();
        }
        // Stream progress ends the episode — the real exit path, then the
        // flag reset mirroring streaming.rs's progress gate.
        exit_reconnecting(&pool, &tx, &agent.id).await;
        state.entered_reconnecting = false;
        state.attempt = 0;
        let signal = itx.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            signal.send(Some(InterruptCause::OperatorStop)).unwrap();
        });
        assert_eq!(
            llm_failure_backoff(
                &pool,
                &tx,
                &agent.id,
                http_error(503),
                false,
                &mut state,
                &mut irx,
            )
            .await
            .unwrap(),
            Some(InterruptCause::OperatorStop)
        );
        wake.await.unwrap();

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
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap();
        db::transition_agent_status(
            &pool,
            &agent.id,
            db::AgentStatus::Idle,
            db::AgentStatus::Executing,
        )
        .await
        .unwrap();
        let (tx, _rx) = broadcast::channel::<SystemEvent>(64);
        let (itx, mut irx) = watch::channel::<Option<InterruptCause>>(None);
        let mut state = RetryState::default();

        let signal = itx.clone();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            signal.send(Some(InterruptCause::OperatorStop)).unwrap();
        });
        let first = llm_failure_backoff(
            &pool,
            &tx,
            &agent.id,
            http_error(500),
            false,
            &mut state,
            &mut irx,
        )
        .await
        .unwrap();
        assert_eq!(first, Some(InterruptCause::OperatorStop));
        wake.await.unwrap();
        itx.send(None).unwrap();
        irx.borrow_and_update();

        state.attempt = MAX_AUTOMATIC_RETRIES;
        let last = llm_failure_backoff(
            &pool,
            &tx,
            &agent.id,
            http_error(500),
            false,
            &mut state,
            &mut irx,
        )
        .await;
        let error = last.expect_err("budget exhaustion must end the turn");
        assert!(
            crate::dispatcher::finalize_terminal_outcome(
                &pool,
                &tx,
                &crate::config::WorkspaceConfig::default(),
                &crate::InterruptMap::default(),
                &agent.id,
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
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let (tx, _rx) = broadcast::channel(64);
        let (_itx, mut irx) = watch::channel(None);
        let mut state = RetryState::default();
        for error in [
            http_error(400),
            http_error(503),
            genai::Error::RequiresApiKey { model_iden: iden() },
        ] {
            assert!(
                llm_failure_backoff(&pool, &tx, &agent.id, error, false, &mut state, &mut irx)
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
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "Scribe", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let (tx, _rx) = broadcast::channel(64);
        let (_itx, mut irx) = watch::channel(None);
        let mut state = RetryState::default();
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
        assert!(llm_failure_backoff(
            &pool,
            &tx,
            &agent.id,
            http_error(500),
            false,
            &mut state,
            &mut irx
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn every_latched_control_prevents_safe_operation_dispatch() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let (events, _rx) = broadcast::channel(8);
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
    fn provider_error_display_does_not_expose_payloads() {
        let error = genai::Error::ChatResponseGeneration {
            model_iden: iden(),
            request_payload: Box::new(json!({"messages": "PRIVATE-PROMPT"})),
            response_body: Box::new(json!("PRIVATE-REPLY")),
            cause: "PRIVATE-CAUSE".into(),
        };
        assert_eq!(
            ExecutorError::Llm(error).to_string(),
            "LLM error: Invalid provider response"
        );
        let error = http_error(401);
        assert_eq!(error_detail(&error), "Provider returned HTTP 401");
    }

    fn iden() -> ModelIden {
        ModelIden::new(AdapterKind::Anthropic, "claude-test")
    }

    fn http_error(code: u16) -> genai::Error {
        genai::Error::HttpError {
            status: reqwest013::StatusCode::from_u16(code).unwrap(),
            canonical_reason: String::new(),
            body: String::new(),
            headers: Default::default(),
        }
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
