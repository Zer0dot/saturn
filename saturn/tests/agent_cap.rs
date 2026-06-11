//! Global persistent-agent cap. Spec: safety rail in
//! `(private notes)`.
//!
//! Coverage groups:
//!   - DB layer: `count_persistent_agents` excludes ephemeral forks and
//!     terminated agents; `check_persistent_agent_cap` returns
//!     `AgentCapError::Reached { current, max }` at the boundary.
//!   - REST gate: `POST /api/v1/agents` returns `429 Too Many Requests`
//!     with `error.code = "agent_cap_reached"` once `max_persistent_agents`
//!     has been hit.
//!   - Feature flag: `limits.enabled = false` disables enforcement
//!     entirely, regardless of the configured ceiling.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::Config;
use saturn::db::{self, AgentStatus};
use tower::ServiceExt;

mod common;

use common::{body_json, make_test_cookie, test_app_with_config, test_pool};

fn config_with_cap(max: usize, enabled: bool) -> Config {
    let mut cfg = Config::default();
    cfg.session.secret =
        Some("test_secret_test_secret_test_secret_test_secret_test_secret_0000".into());
    cfg.credentials.key =
        Some("test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000".into());
    cfg.limits.enabled = enabled;
    cfg.limits.max_persistent_agents = max;
    cfg
}

#[tokio::test]
async fn count_persistent_agents_excludes_ephemeral_forks() {
    let pool = test_pool().await;
    let parent = db::create_agent(&pool, "P", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::create_ephemeral_agent(
        &pool, "F", None, None, None, None, None, None, &parent.id, None,
    )
    .await
    .unwrap();

    let count = db::count_persistent_agents(&pool).await.unwrap();
    assert_eq!(
        count, 1,
        "fork must not count toward the persistent-agent total"
    );
}

#[tokio::test]
async fn count_persistent_agents_excludes_terminated() {
    let pool = test_pool().await;
    let a = db::create_agent(&pool, "alive", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let b = db::create_agent(&pool, "dead", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let transitioned =
        db::transition_agent_status(&pool, &b.id, AgentStatus::Idle, AgentStatus::Terminated)
            .await
            .unwrap();
    assert!(transitioned, "status transition must apply");

    let count = db::count_persistent_agents(&pool).await.unwrap();
    assert_eq!(count, 1, "terminated agents must free a slot");
    let _ = a; // bind to silence unused
}

#[tokio::test]
async fn check_cap_returns_reached_at_boundary() {
    let pool = test_pool().await;
    db::create_agent(&pool, "a", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::create_agent(&pool, "b", None, None, None, None, None, None, false)
        .await
        .unwrap();

    // Below cap: Ok.
    db::check_persistent_agent_cap(&pool, 3).await.unwrap();

    // At cap: Reached.
    let err = db::check_persistent_agent_cap(&pool, 2)
        .await
        .expect_err("expected cap to be reached");
    match err {
        db::AgentCapError::Reached { current, max } => {
            assert_eq!(current, 2);
            assert_eq!(max, 2);
        }
        other => panic!("expected Reached, got {other:?}"),
    }
}

#[tokio::test]
async fn post_agents_returns_429_when_cap_reached() {
    let (app, pool) = test_app_with_config(config_with_cap(2, true)).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    // Fill the cap directly via the DB so the test doesn't depend on multiple
    // REST calls succeeding in a specific order.
    db::create_agent(&pool, "first", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::create_agent(&pool, "second", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"title":"overflow"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "agent_cap_reached");
}

#[tokio::test]
async fn post_agents_succeeds_under_cap() {
    let (app, _pool) = test_app_with_config(config_with_cap(5, true)).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"title":"first-under-cap"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn post_agents_bypasses_cap_when_limits_disabled() {
    // Cap is 1, but enabled=false should waive enforcement entirely.
    let (app, pool) = test_app_with_config(config_with_cap(1, false)).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    db::create_agent(&pool, "first", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/agents")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"title":"past-cap-but-disabled"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "limits.enabled=false must waive the cap even when count >= max"
    );
}
