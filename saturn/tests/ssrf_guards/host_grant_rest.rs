//! The audit surface: canvas-wide list + per-agent revoke, and the property
//! that matters most — a revoked host stops being reachable on the very next
//! request, with no cache to invalidate.

use super::support::{grant, guard_for};
use crate::common::{create_test_agent, test_app, Api};
use axum::http::StatusCode;

fn revoke_uri(agent_id: &str, host: &str) -> String {
    format!("/api/v1/agents/{agent_id}/host-grants?host={host}")
}

async fn grant_count(pool: &sqlx::SqlitePool, agent_id: &str) -> usize {
    saturn::db::get_agent_host_grants(pool, agent_id)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn list_reports_every_live_agent_grant() {
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "beta", None).await;
    grant(&pool, &a.id, "nas.internal", &["10.1.2.3"]).await;
    grant(&pool, &b.id, "nas.internal", &["10.1.2.3"]).await;
    grant(&pool, &b.id, "ci.vpn", &["10.0.5.20"]).await;

    let rows = api.get("/api/v1/host-grants").await.ok();
    let rows = rows.as_array().unwrap();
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
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "doomed", None).await;
    grant(&pool, &agent.id, "nas.internal", &["10.1.2.3"]).await;
    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let rows = api.get("/api/v1/host-grants").await.body;
    assert!(
        rows.as_array().unwrap().is_empty(),
        "a terminated agent's grants are already unreachable; don't clutter the audit view"
    );
}

/// The whole point of revoke: reach must stop on the next request. No cache
/// exists to invalidate, and this test is what keeps it that way.
#[tokio::test]
async fn revoke_stops_reach_immediately() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "revokee", None).await;
    grant(&pool, &agent.id, "10.0.0.5", &["10.0.0.5", "10.0.0.6"]).await;
    assert!(guard_for(&pool, &agent.id, "http://10.0.0.5/")
        .await
        .is_ok());

    let uri = revoke_uri(&agent.id, "10.0.0.5");
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);

    assert!(
        guard_for(&pool, &agent.id, "http://10.0.0.5/")
            .await
            .is_err(),
        "revoked host must be refused on the very next request"
    );
    assert_eq!(
        grant_count(&pool, &agent.id).await,
        0,
        "both addresses minted by that one approval are gone"
    );
}

#[tokio::test]
async fn revoke_leaves_other_hosts_and_other_agents_alone() {
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "alpha", None).await;
    let b = create_test_agent(&pool, "beta", None).await;
    for agent in [&a, &b] {
        grant(&pool, &agent.id, "nas.internal", &["10.1.2.3"]).await;
    }
    grant(&pool, &a.id, "ci.vpn", &["10.0.5.20"]).await;

    api.delete(&revoke_uri(&a.id, "nas.internal")).await;

    let remaining = saturn::db::get_agent_host_grants(&pool, &a.id)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1, "alpha keeps its other host");
    assert_eq!(remaining[0].host, "ci.vpn");
    assert_eq!(
        grant_count(&pool, &b.id).await,
        1,
        "beta's grant for the same host survives"
    );
}

/// Revoke must canonicalize the way the guard does, or an IPv6 grant (stored
/// bracketed) reports success while leaving the row — and the reach — in place.
#[tokio::test]
async fn revoke_canonicalizes_ipv6_and_uppercase_hosts() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "v6", None).await;
    grant(&pool, &agent.id, "[fd00::1]", &["fd00::1"]).await;
    grant(&pool, &agent.id, "nas.internal", &["10.1.2.3"]).await;
    assert!(guard_for(&pool, &agent.id, "http://[fd00::1]/")
        .await
        .is_ok());

    let reply = api.delete(&revoke_uri(&agent.id, "fd00::1")).await;
    assert_eq!(
        reply.status,
        StatusCode::NO_CONTENT,
        "a bare IPv6 literal must revoke the bracketed row"
    );
    assert!(guard_for(&pool, &agent.id, "http://[fd00::1]/")
        .await
        .is_err());

    let uri = revoke_uri(&agent.id, "NAS.Internal");
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    assert_eq!(grant_count(&pool, &agent.id).await, 0);
}

#[tokio::test]
async fn revoking_an_unheld_host_is_a_404() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "empty", None).await;
    let reply = api.delete(&revoke_uri(&agent.id, "nas.internal")).await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "reporting success for a grant that never existed hides typos"
    );
}

#[tokio::test]
async fn host_grant_routes_require_a_session() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app).get("/api/v1/host-grants").await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
}
