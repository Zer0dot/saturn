//! Behavioral coverage for the executor's genai-error halt path and
//! `POST /agents/:id/retry`. Locks the contract:
//! - `ExecutorError::Llm` transitions a persistent agent to `Errored`,
//!   persists `agents.error_message`, fires `AgentStatusChanged`+`AgentErrored`,
//!   skips the Executing→Idle flip, and is excluded from `list_ready_agents`.
//! - `POST /retry` clears it (200); 409 `not_errored` if not errored,
//!   409 `not_retryable` for ephemeral forks, 404 if missing.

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
    // status='executing' filter guards against retro-halting non-executing agents.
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
    // Errored agent with unprocessed inbox must not be picked by list_ready_agents.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "victim", None).await;
    set_executing(&pool, &agent.id).await;
    db::set_agent_errored(&pool, &agent.id, "halt")
        .await
        .unwrap();
    crate::common::create_test_message(&pool, &agent.id, "queued work").await;

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().all(|r| r.agent.id != agent.id),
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

/// Retry force-truncates history, but ONLY after a compaction halt. Every
/// other cause (missing key, provider 5xx) leaves history that compaction can
/// still summarize — dropping rows there destroys recoverable context.
#[tokio::test]
async fn retry_only_truncates_history_after_a_compaction_halt() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;

    let over_threshold = "lorem ipsum dolor sit amet ".repeat(40_000);
    let seed = |id: String| {
        let pool = pool.clone();
        let text = over_threshold.clone();
        async move {
            for _ in 0..3 {
                let m = genai::chat::ChatMessage::user(text.clone());
                db::append_history_message(&pool, &id, &m, None, Some("self"))
                    .await
                    .unwrap();
            }
        }
    };

    let retry = |id: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/agents/{id}/retry"))
                    .header("Cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    // Halted on a provider error: history must survive untouched.
    let byok = crate::common::create_test_agent(&pool, "byok-halt", None).await;
    seed(byok.id.clone()).await;
    set_executing(&pool, &byok.id).await;
    db::set_agent_errored(
        &pool,
        &byok.id,
        "LLM error: no provider key set for 'openai'",
    )
    .await
    .unwrap();
    let before = db::get_own_history_rowids(&pool, &byok.id).await.unwrap();
    let resp = retry(byok.id.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["history_rows_dropped"], 0);
    assert_eq!(
        db::get_own_history_rowids(&pool, &byok.id).await.unwrap(),
        before,
        "a non-compaction halt must not cost history"
    );

    // Halted on compaction: truncation is the only way back.
    let stuck = crate::common::create_test_agent(&pool, "compaction-halt", None).await;
    seed(stuck.id.clone()).await;
    set_executing(&pool, &stuck.id).await;
    let msg = format!(
        "LLM error: {}: LLM returned no summary",
        saturn::dispatcher::COMPACTION_HALT_MESSAGE
    );
    db::set_agent_errored(&pool, &stuck.id, &msg).await.unwrap();
    let resp = retry(stuck.id.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        body["history_rows_dropped"].as_u64().unwrap() > 0,
        "a compaction halt must be escapable: {body}"
    );
}

#[tokio::test]
async fn retry_truncation_leaves_room_for_the_prompt_the_guard_measures() {
    // The guard the retried turn faces counts history + system prompt + tool
    // schemas. Truncating history to the bare threshold trips it again on
    // round one, burning the turn's only call on the same doomed compaction.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "budget-halt", None).await;
    // Rows small enough that the retained set can land just under the
    // threshold — one huge row would clear it by luck, not by budget.
    let row = "lorem ipsum dolor sit amet ".repeat(700);
    for _ in 0..50 {
        let m = genai::chat::ChatMessage::user(row.clone());
        db::append_history_message(&pool, &agent.id, &m, None, Some("self"))
            .await
            .unwrap();
    }
    set_executing(&pool, &agent.id).await;
    let msg = format!(
        "LLM error: {}: LLM returned no summary",
        saturn::dispatcher::COMPACTION_HALT_MESSAGE
    );
    db::set_agent_errored(&pool, &agent.id, &msg).await.unwrap();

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
async fn retry_endpoint_returns_409_for_non_errored_agent() {
    // Idle/Executing/Terminated all return 409 — retry only applies to errored agents.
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
async fn retry_endpoint_rejects_ephemeral_fork() {
    // Forks terminate on LLM error instead of parking errored; a retried
    // fork would come back as an unreapable ghost.
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let fork = db::create_ephemeral_agent(
        &pool, "fork", None, None, None, None, None, None, &parent.id, None,
    )
    .await
    .unwrap();
    set_executing(&pool, &fork.id).await;
    db::set_agent_errored(&pool, &fork.id, "boom")
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/retry", fork.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["code"], "not_retryable");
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
    // Drives the halt helper directly to assert event shape sans a fake genai client.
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
    // Race: agent terminates mid-turn before halt runs; `executing` filter loses →
    // no row update/SSE, but still returns true (worker won't reset a terminated row).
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

    // No events fire — agent was already Terminated (Ok(false) branch).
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
    // Round-trip: error → retry → queued message is picked up again (same context).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "worker", None).await;
    set_executing(&pool, &agent.id).await;
    crate::common::create_test_message(&pool, &agent.id, "do the thing").await;
    db::set_agent_errored(&pool, &agent.id, "transient blip")
        .await
        .unwrap();

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(ready.iter().all(|r| r.agent.id != agent.id));

    db::clear_agent_error(&pool, &agent.id).await.unwrap();

    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        ready.iter().any(|r| r.agent.id == agent.id),
        "after retry, the dispatcher must see the agent + queued message"
    );
}
