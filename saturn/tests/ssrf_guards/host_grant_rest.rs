//! The audit surface: canvas-wide list + per-agent revoke, and the property
//! that matters most — a revoked host stops being reachable on the very next
//! request, with no cache to invalidate.

use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::tools::ssrf_guard::{agent_host_grants, validate_url_for_ssrf};
use tower::ServiceExt;

async fn send(
    app: &axum::Router,
    cookie: &str,
    method: Method,
    uri: &str,
) -> (StatusCode, Vec<u8>) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("Cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn reaches(pool: &sqlx::SqlitePool, agent_id: &str, url: &str) -> bool {
    let grants = agent_host_grants(pool, agent_id).await;
    validate_url_for_ssrf(url, &grants).is_ok()
}

#[tokio::test]
async fn list_reports_every_live_agent_grant() {
    let (app, pool, cookie) = test_app_authed().await;
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "beta", None).await;

    saturn::db::add_agent_host_grant(&pool, &a.id, "nas.internal", &["10.1.2.3".to_string()])
        .await
        .unwrap();
    saturn::db::add_agent_host_grant(&pool, &b.id, "nas.internal", &["10.1.2.3".to_string()])
        .await
        .unwrap();
    saturn::db::add_agent_host_grant(&pool, &b.id, "ci.vpn", &["10.0.5.20".to_string()])
        .await
        .unwrap();

    let (status, body) = send(&app, &cookie, Method::GET, "/api/v1/host-grants").await;
    assert_eq!(status, 200);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(rows.len(), 3);
    // Titles ride along so the audit view needs no second lookup.
    assert!(rows
        .iter()
        .any(|r| r["agent_title"] == "alpha" && r["host"] == "nas.internal"));
    assert!(rows
        .iter()
        .any(|r| r["agent_title"] == "beta" && r["host"] == "ci.vpn"));
    assert!(rows.iter().all(|r| r["granted_at"].as_i64().unwrap() > 0));
}

#[tokio::test]
async fn terminated_agents_drop_out_of_the_list() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "doomed", None).await;
    saturn::db::add_agent_host_grant(&pool, &agent.id, "nas.internal", &["10.1.2.3".to_string()])
        .await
        .unwrap();

    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let (_, body) = send(&app, &cookie, Method::GET, "/api/v1/host-grants").await;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
    assert!(
        rows.is_empty(),
        "a terminated agent's grants are already unreachable; don't clutter the audit view"
    );
}

/// The whole point of revoke: reach must stop on the next request. No cache
/// exists to invalidate, and this test is what keeps it that way.
#[tokio::test]
async fn revoke_stops_reach_immediately() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "revokee", None).await;
    saturn::db::add_agent_host_grant(
        &pool,
        &agent.id,
        "10.0.0.5",
        &["10.0.0.5".to_string(), "10.0.0.6".to_string()],
    )
    .await
    .unwrap();
    assert!(reaches(&pool, &agent.id, "http://10.0.0.5/").await);

    let (status, _) = send(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/v1/agents/{}/host-grants?host=10.0.0.5", agent.id),
    )
    .await;
    assert_eq!(status, 204);

    assert!(
        !reaches(&pool, &agent.id, "http://10.0.0.5/").await,
        "revoked host must be refused on the very next request"
    );
    // Both addresses minted by that one approval are gone.
    assert!(saturn::db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn revoke_leaves_other_hosts_and_other_agents_alone() {
    let (app, pool, cookie) = test_app_authed().await;
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "beta", None).await;
    for agent in [&a, &b] {
        saturn::db::add_agent_host_grant(&pool, &agent.id, "nas.internal", &["10.1.2.3".into()])
            .await
            .unwrap();
    }
    saturn::db::add_agent_host_grant(&pool, &a.id, "ci.vpn", &["10.0.5.20".into()])
        .await
        .unwrap();

    send(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/v1/agents/{}/host-grants?host=nas.internal", a.id),
    )
    .await;

    let remaining = saturn::db::get_agent_host_grants(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1, "alpha keeps its other host");
    assert_eq!(remaining[0].host, "ci.vpn");
    assert_eq!(
        saturn::db::get_agent_host_grants(&pool, &b.id)
            .await
            .unwrap()
            .len(),
        1,
        "beta's grant for the same host survives"
    );
}

/// Revoke must canonicalize the way the guard does, or an IPv6 grant (stored
/// bracketed) reports success while leaving the row — and the reach — in place.
#[tokio::test]
async fn revoke_canonicalizes_ipv6_and_uppercase_hosts() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "v6", None).await;
    saturn::db::add_agent_host_grant(&pool, &agent.id, "[fd00::1]", &["fd00::1".to_string()])
        .await
        .unwrap();
    saturn::db::add_agent_host_grant(&pool, &agent.id, "nas.internal", &["10.1.2.3".to_string()])
        .await
        .unwrap();
    assert!(reaches(&pool, &agent.id, "http://[fd00::1]/").await);

    // Bare literal in, bracketed row matched.
    let (status, _) = send(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/v1/agents/{}/host-grants?host=fd00::1", agent.id),
    )
    .await;
    assert_eq!(
        status, 204,
        "a bare IPv6 literal must revoke the bracketed row"
    );
    assert!(!reaches(&pool, &agent.id, "http://[fd00::1]/").await);

    // Uppercase in, lowercase row matched.
    let (status, _) = send(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/v1/agents/{}/host-grants?host=NAS.Internal", agent.id),
    )
    .await;
    assert_eq!(status, 204);
    assert!(saturn::db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn revoking_an_unheld_host_is_a_404() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "empty", None).await;

    let (status, _) = send(
        &app,
        &cookie,
        Method::DELETE,
        &format!("/api/v1/agents/{}/host-grants?host=nas.internal", agent.id),
    )
    .await;
    assert_eq!(
        status, 404,
        "reporting success for a grant that never existed hides typos"
    );
}

#[tokio::test]
async fn host_grant_routes_require_a_session() {
    let (app, _pool, _cookie) = test_app_authed().await;
    let (status, _) = send(&app, "", Method::GET, "/api/v1/host-grants").await;
    assert_eq!(status, 401);
}
