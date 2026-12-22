//! Behavioral coverage for the executor's genai-error halt path and
//! `POST /agents/:id/retry`. Locks the contract:
//! - `ExecutorError::Llm` transitions a persistent agent to `Errored`,
//!   persists `agents.error_message`, fires `AgentStatusChanged`+`AgentErrored`,
//!   skips the Executing→Idle flip, and is excluded from `list_ready_agents`.
//! - `POST /retry` clears it (200); 409 `not_errored` if not errored,
//!   409 `not_retryable` for ephemeral forks, 404 if missing.

use axum::http::{Method, StatusCode};
use genai::chat::ChatMessage;
use saturn::db::{self, Agent, AgentStatus};
use saturn::dispatcher::{halt_agent_on_llm_error, COMPACTION_HALT_MESSAGE};
use saturn::events::SystemEvent;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, fork, test_pool, Api, Reply,
};
use crate::support::set_executing;

/// An agent halted mid-turn with `error`.
async fn errored_agent(pool: &SqlitePool, title: &str, error: &str) -> Agent {
    let agent = create_test_agent(pool, title, None).await;
    set_executing(pool, &agent.id).await;
    assert!(db::set_agent_errored(pool, &agent.id, error).await.unwrap());
    agent
}

async fn retry(api: &Api, id: &str) -> Reply {
    let uri = format!("/api/v1/agents/{id}/retry");
    api.call(Method::POST, &uri, None).await
}

async fn is_ready(pool: &SqlitePool, id: &str) -> bool {
    let ready = db::list_ready_agents(pool).await.unwrap();
    ready.iter().any(|r| r.agent.id == id)
}

/// `set_agent_errored` only halts executing agents and `clear_agent_error`
/// only clears errored ones; an errored agent's queued message keeps it out of
/// the ready list until cleared.
#[tokio::test]
async fn errored_state_round_trips_and_gates_dispatch() {
    let pool = test_pool().await;
    let idle = create_test_agent(&pool, "idle", None).await;
    let halted = db::set_agent_errored(&pool, &idle.id, "test")
        .await
        .unwrap();
    assert!(!halted, "idle agent must not transition to errored");
    let cleared = db::clear_agent_error(&pool, &idle.id).await.unwrap();
    assert!(!cleared, "non-errored agent must not be touched by clear");
    let row = agent_row(&pool, &idle.id).await;
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(row.error_message.is_none());

    let agent = errored_agent(&pool, "victim", "rate limit exceeded").await;
    create_test_message(&pool, &agent.id, "queued work").await;
    let row = agent_row(&pool, &agent.id).await;
    assert_eq!(row.status, AgentStatus::Errored);
    assert_eq!(row.error_message.as_deref(), Some("rate limit exceeded"));
    assert!(
        !is_ready(&pool, &agent.id).await,
        "errored agent must be excluded from list_ready_agents"
    );

    assert!(db::clear_agent_error(&pool, &agent.id).await.unwrap());
    let row = agent_row(&pool, &agent.id).await;
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(
        row.error_message.is_none(),
        "error_message must be NULL after clear"
    );
    assert!(
        is_ready(&pool, &agent.id).await,
        "after retry, the dispatcher must see the agent + queued message"
    );
}

#[tokio::test]
async fn retry_endpoint_clears_errored_state_and_returns_200() {
    let (api, pool) = Api::authed().await;
    let agent = errored_agent(&pool, "victim", "boom").await;

    assert_eq!(retry(&api, &agent.id).await.ok()["retried"], true);
    let row = agent_row(&pool, &agent.id).await;
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(row.error_message.is_none());
}

/// Only errored persistent agents are retryable. Forks terminate on LLM error
/// instead of parking errored; a retried fork would be an unreapable ghost.
#[tokio::test]
async fn retry_endpoint_rejects_non_errored_forks_and_missing_agents() {
    let (api, pool) = Api::authed().await;
    let idle = create_test_agent(&pool, "idle", None).await;
    let executing = create_test_agent(&pool, "executing", None).await;
    set_executing(&pool, &executing.id).await;
    let terminated = create_test_agent(&pool, "terminated", None).await;
    db::transition_agent_status(
        &pool,
        &terminated.id,
        AgentStatus::Idle,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();
    let parent = create_test_agent(&pool, "parent", None).await;
    let errored_fork = fork(&pool, "fork", &parent, None).await;
    set_executing(&pool, &errored_fork.id).await;
    db::set_agent_errored(&pool, &errored_fork.id, "boom")
        .await
        .unwrap();

    let conflict = StatusCode::CONFLICT;
    for (why, id, status, code) in [
        ("idle", idle.id.as_str(), conflict, Some("not_errored")),
        ("executing", &executing.id, conflict, Some("not_errored")),
        ("terminated", &terminated.id, conflict, Some("not_errored")),
        (
            "errored fork",
            &errored_fork.id,
            conflict,
            Some("not_retryable"),
        ),
        ("missing", "does-not-exist", StatusCode::NOT_FOUND, None),
    ] {
        let reply = retry(&api, id).await;
        assert_eq!(reply.status, status, "retry {why}");
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "retry {why}");
        }
    }
}

/// Retry force-truncates history, but ONLY after a compaction halt. Every
/// other cause (missing key, provider 5xx) leaves history that compaction can
/// still summarize — dropping rows there destroys recoverable context.
#[tokio::test]
async fn retry_only_truncates_history_after_a_compaction_halt() {
    let (api, pool) = Api::authed().await;
    let over_threshold = "lorem ipsum dolor sit amet ".repeat(40_000);
    let compaction_halt = format!("LLM error: {COMPACTION_HALT_MESSAGE}: LLM returned no summary");

    for (title, error, truncates) in [
        (
            "byok-halt",
            "LLM error: no provider key set for 'openai'",
            false,
        ),
        ("compaction-halt", compaction_halt.as_str(), true),
    ] {
        let agent = create_test_agent(&pool, title, None).await;
        for _ in 0..3 {
            let m = ChatMessage::user(over_threshold.clone());
            db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
                .await
                .unwrap();
        }
        set_executing(&pool, &agent.id).await;
        db::set_agent_errored(&pool, &agent.id, error)
            .await
            .unwrap();
        let before = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();

        let body = retry(&api, &agent.id).await.ok();
        let dropped = body["history_rows_dropped"].as_u64().unwrap();
        let after = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
        if truncates {
            assert!(dropped > 0, "a compaction halt must be escapable: {body}");
        } else {
            assert_eq!(dropped, 0, "{title}");
            assert_eq!(after, before, "a non-compaction halt must not cost history");
        }
    }
}

/// The guard the retried turn faces counts history + system prompt + tool
/// schemas. Truncating history to the bare threshold trips it again on round
/// one, burning the turn's only call on the same doomed compaction.
#[tokio::test]
async fn retry_truncation_leaves_room_for_the_prompt_the_guard_measures() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "budget-halt", None).await;
    // Rows small enough that the retained set can land just under the
    // threshold — one huge row would clear it by luck, not by budget.
    let row = "lorem ipsum dolor sit amet ".repeat(700);
    for _ in 0..50 {
        let m = ChatMessage::user(row.clone());
        db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    set_executing(&pool, &agent.id).await;
    let msg = format!("LLM error: {COMPACTION_HALT_MESSAGE}: LLM returned no summary");
    db::set_agent_errored(&pool, &agent.id, &msg).await.unwrap();

    retry(&api, &agent.id).await.ok();
    let left = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let prompt = saturn::context::count_history_tokens(&left)
        + saturn::context::count_tools_def_tokens(&saturn::tools::get_tool_definitions());
    // A quarter of the threshold stands in for what this can't measure: the
    // system prompt, MCP/integration tools and skills the guard also counts.
    let threshold = saturn::config::Config::default().context.compact_threshold;
    let ceiling = threshold * 3 / 4;
    assert!(
        prompt < ceiling,
        "retried prompt {prompt} leaves no room under the {threshold} guard"
    );
}

#[tokio::test]
async fn agent_errored_sse_carries_error_message() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(16);
    let transitioned = halt_agent_on_llm_error(&pool, &tx, &agent.id, "rate limit exceeded").await;
    assert!(transitioned);

    let events = drain(&mut rx);
    assert!(
        events.iter().any(|ev| matches!(ev,
            SystemEvent::AgentStatusChanged { id, status } if *id == agent.id && status == "errored")),
        "AgentStatusChanged{{status: errored}} must fire"
    );
    let errors: Vec<&String> = events
        .iter()
        .filter_map(|ev| match ev {
            SystemEvent::AgentErrored { id, error_message } if *id == agent.id => {
                Some(error_message)
            }
            _ => None,
        })
        .collect();
    assert!(!errors.is_empty(), "AgentErrored event must fire");
    for error in errors {
        assert!(
            error.contains("rate limit exceeded"),
            "AgentErrored must carry the LLM error text, got: {error}"
        );
    }
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Errored
    );
}

/// Race: the agent terminates mid-turn before the halt runs; the `executing`
/// filter loses, so no row update or SSE, yet the halt still reports handled.
#[tokio::test]
async fn halt_helper_filters_on_executing_and_skips_events_when_status_lost() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;
    db::transition_agent_status(
        &pool,
        &agent.id,
        AgentStatus::Executing,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(16);
    assert!(
        halt_agent_on_llm_error(&pool, &tx, &agent.id, "boom").await,
        "lost race still reports handled so the worker won't reset a terminated row"
    );

    assert!(
        drain(&mut rx).is_empty(),
        "no events for a terminated agent"
    );
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Terminated,
        "terminated agent must NOT be retro-halted into errored"
    );
}
