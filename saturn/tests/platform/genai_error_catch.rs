//! Behavioral coverage for the executor's genai-error halt path and the
//! `POST /agents/:id/retry` endpoint.
//!
//! Locks the contract laid out in `(private notes)`:
//! - When the executor returns `ExecutorError::Llm(_)`, the dispatcher's
//!   catch path transitions the agent to `Errored` with the error message
//!   persisted in `agents.error_message`, fires `AgentStatusChanged` +
//!   `AgentErrored` SSE events, and skips the Executing→Idle flip.
//! - Errored agents are excluded from `list_ready_agents`.
//! - `POST /retry` clears the errored state, emits `AgentStatusChanged{idle}`,
//!   and returns 200. 409 for non-errored; 404 for missing.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use saturn::db::{self, AgentStatus};
use saturn::dispatcher::halt_agent_on_llm_error;
use saturn::events::SystemEvent;
use tokio::sync::broadcast;
use tower::ServiceExt;

async fn set_executing(pool: &sqlx::SqlitePool, id: &str) {
    db::transition_agent_status(pool, id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();
}

#[tokio::test]
async fn set_agent_errored_persists_error_message_and_status() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;

    let updated = db::set_agent_errored(&pool, &agent.id, "rate limit exceeded")
        .await
        .unwrap();
    assert!(updated);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Errored);
    assert_eq!(row.error_message.as_deref(), Some("rate limit exceeded"));
}

#[tokio::test]
async fn set_agent_errored_filters_on_executing_status() {
    // Idle / Terminated / already-Errored agents must not be retroactively
    // halted by a race with set_agent_errored. The filter on status='executing'
    // is the race guard.
    let pool = crate::common::test_pool().await;
    let idle = crate::common::create_test_agent(&pool, "idle", None).await;
    let updated = db::set_agent_errored(&pool, &idle.id, "test")
        .await
        .unwrap();
    assert!(!updated, "idle agent must not transition to errored");

    let row = db::get_agent(&pool, &idle.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(row.error_message.is_none());
}

#[tokio::test]
async fn clear_agent_error_round_trips_state() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;
    db::set_agent_errored(&pool, &agent.id, "boom")
        .await
        .unwrap();

    let cleared = db::clear_agent_error(&pool, &agent.id).await.unwrap();
    assert!(cleared);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(
        row.error_message.is_none(),
        "error_message must be NULL after clear"
    );
}

#[tokio::test]
async fn clear_agent_error_filters_on_errored_status() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "idle", None).await;

    let cleared = db::clear_agent_error(&pool, &agent.id).await.unwrap();
    assert!(!cleared, "non-errored agent must not be touched by clear");

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle);
}

#[tokio::test]
async fn errored_agent_excluded_from_list_ready_agents() {
    // An errored agent with an unprocessed inbox message must NOT be picked
    // by the dispatcher's selection query — otherwise the bug we just closed
    // (silent re-dispatch loop) returns.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;
    db::set_agent_errored(&pool, &agent.id, "halt")
        .await
        .unwrap();
    crate::common::create_test_message(&pool, &agent.id, "queued work").await;

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().all(|a| a.id != agent.id),
        "errored agent must be excluded from list_ready_agents"
    );
}

#[tokio::test]
async fn retry_endpoint_clears_errored_state_and_returns_200() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;
    db::set_agent_errored(&pool, &agent.id, "boom")
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/retry", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["retried"], true);

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Idle);
    assert!(row.error_message.is_none());
}

#[tokio::test]
async fn retry_endpoint_returns_409_for_non_errored_agent() {
    // Idle / Executing / Terminated all return 409. Locks the conflict
    // contract — retry only applies to errored agents.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let idle = crate::common::create_test_agent(&pool, "idle", None).await;
    let executing = crate::common::create_test_agent(&pool, "executing", None).await;
    set_executing(&pool, &executing.id).await;
    let terminated = crate::common::create_test_agent(&pool, "terminated", None).await;
    db::transition_agent_status(
        &pool,
        &terminated.id,
        AgentStatus::Idle,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();

    for agent_id in [&idle.id, &executing.id, &terminated.id] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/agents/{}/retry", agent_id))
                    .header("Cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::CONFLICT,
            "retry on non-errored agent ({}) must be 409",
            agent_id
        );
    }
}

#[tokio::test]
async fn retry_endpoint_returns_404_for_missing_agent() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/agents/does-not-exist/retry")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agent_errored_sse_carries_error_message() {
    // Drive the dispatcher's halt helper directly and assert both events
    // land on the broadcast channel with the right shape. Avoids spinning
    // up a fake genai client to exercise the integration end-to-end.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;

    let (tx, mut rx) = broadcast::channel::<SystemEvent>(16);
    let transitioned = halt_agent_on_llm_error(&pool, &tx, &agent.id, "rate limit exceeded").await;
    assert!(transitioned);

    let mut saw_status = false;
    let mut saw_errored = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            SystemEvent::AgentStatusChanged { ref id, ref status }
                if id == &agent.id && status == "errored" =>
            {
                saw_status = true;
            }
            SystemEvent::AgentErrored {
                ref id,
                ref error_message,
            } if id == &agent.id => {
                assert!(
                    error_message.contains("rate limit exceeded"),
                    "AgentErrored must carry the LLM error text, got: {}",
                    error_message
                );
                saw_errored = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_status,
        "AgentStatusChanged{{status: errored}} must fire"
    );
    assert!(saw_errored, "AgentErrored event must fire");

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Errored);
}

#[tokio::test]
async fn halt_helper_filters_on_executing_and_skips_events_when_status_lost() {
    // Race: agent gets terminated mid-turn before halt_agent_on_llm_error
    // runs. The status filter on `executing` loses → no row update → no SSE
    // events. The helper returns true for the idle_set flag (so the worker
    // doesn't try to set it on what's now a terminated row), but emits
    // nothing.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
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
    let _ok_to_set_idle = halt_agent_on_llm_error(&pool, &tx, &agent.id, "boom").await;

    // No events should fire — the agent was already Terminated when the
    // halt landed. (Ok(false) branch in set_agent_errored.)
    assert!(rx.try_recv().is_err());

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(
        row.status,
        AgentStatus::Terminated,
        "terminated agent must NOT be retro-halted into errored"
    );
}

#[tokio::test]
async fn retried_agent_redispatches_with_same_unprocessed_message() {
    // Round-trip: error → retry → message still queued → next list_ready_agents
    // tick picks it up. Locks the "retry re-dispatches with the same context"
    // contract that the user picked at spec-time.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    crate::common::create_test_message(&pool, &agent.id, "do the thing").await;
    db::set_agent_errored(&pool, &agent.id, "transient blip")
        .await
        .unwrap();

    // Excluded while errored:
    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(ready.iter().all(|a| a.id != agent.id));

    // Operator retries:
    db::clear_agent_error(&pool, &agent.id).await.unwrap();

    // Now picked up:
    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|a| a.id == agent.id),
        "after retry, the dispatcher must see the agent + queued message"
    );
}
