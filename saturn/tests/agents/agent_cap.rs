//! Global persistent-agent cap, a safety rail.
//!
//! - DB: `count_persistent_agents` excludes forks + terminated; cap check
//!   errors `Reached{current,max}` at boundary.
//! - REST: POST /agents, continue and duplicate 429 `agent_cap_reached` at the
//!   max; restore's cap is pinned in `restore.rs`.
//! - `limits.enabled=false` disables enforcement regardless of ceiling.

use axum::http::StatusCode;
use saturn::config::Config;
use saturn::db::{self, AgentStatus};
use serde_json::json;

use crate::common::{create_test_agent, fork, test_app_with_config, test_config, test_pool, Api};
use crate::copy_support::{identity_fork, seed_source};

fn cap_config(max: usize, enabled: bool) -> Config {
    let mut cfg = test_config();
    cfg.limits.enabled = enabled;
    cfg.limits.max_persistent_agents = max;
    cfg
}

#[tokio::test]
async fn count_persistent_agents_excludes_forks_and_terminated() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "P", None).await;
    fork(&pool, "F", &parent, None).await;
    let count = db::count_persistent_agents(&pool).await.unwrap();
    assert_eq!(
        count, 1,
        "fork must not count toward the persistent-agent total"
    );

    let dead = create_test_agent(&pool, "dead", None).await;
    let transitioned =
        db::transition_agent_status(&pool, &dead.id, AgentStatus::Idle, AgentStatus::Terminated)
            .await
            .unwrap();
    assert!(transitioned, "status transition must apply");
    let count = db::count_persistent_agents(&pool).await.unwrap();
    assert_eq!(count, 1, "terminated agents must free a slot");
}

#[tokio::test]
async fn check_cap_returns_reached_at_boundary() {
    let pool = test_pool().await;
    create_test_agent(&pool, "a", None).await;
    create_test_agent(&pool, "b", None).await;

    db::check_persistent_agent_cap(&pool, 3).await.unwrap();

    let err = db::check_persistent_agent_cap(&pool, 2)
        .await
        .expect_err("expected cap to be reached");
    assert!(
        matches!(err, db::AgentCapError::Reached { current: 2, max: 2 }),
        "expected Reached {{ current: 2, max: 2 }}, got {err:?}"
    );
}

#[tokio::test]
async fn agent_creating_routes_429_at_the_cap() {
    let (app, pool) = test_app_with_config(cap_config(1, true)).await;
    let api = Api::login(&app, "test_user").await;
    let source = seed_source(&pool).await;
    let fork = identity_fork(&pool, &source).await;

    for (uri, body) in [
        ("/api/v1/agents".to_string(), json!({"title": "overflow"})),
        (format!("/api/v1/agents/{}/continue", fork.id), json!({})),
        (format!("/api/v1/agents/{}/duplicate", source.id), json!({})),
    ] {
        api.post(&uri, body)
            .await
            .code(StatusCode::TOO_MANY_REQUESTS, "agent_cap_reached");
    }
}

#[tokio::test]
async fn post_agents_succeeds_under_the_cap_or_with_limits_disabled() {
    for (max, enabled, why) in [
        (5, true, "one agent is under a cap of five"),
        (
            1,
            false,
            "limits.enabled=false must waive the cap even when count >= max",
        ),
    ] {
        let (app, pool) = test_app_with_config(cap_config(max, enabled)).await;
        let api = Api::login(&app, "test_user").await;
        create_test_agent(&pool, "first", None).await;

        let reply = api.post("/api/v1/agents", json!({"title": "next"})).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{why}: {}", reply.text);
    }
}
