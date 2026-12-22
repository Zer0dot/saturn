//! Per-agent private-host grants: an approved `(host, ip)` pair opens the SSRF
//! guard for that agent only, hard-denied addresses stay shut regardless, and
//! the `request_private_host` approval callback is what writes the grant.

use super::support::{grant, guard_for};
use crate::common::{create_test_agent, test_pool, Api};
use axum::http::{Method, StatusCode};
use saturn::tools::ssrf_guard::{agent_host_grants, validate_url_for_ssrf, HostGrants};
use serde_json::json;

#[tokio::test]
async fn grant_opens_private_host_for_that_agent_only() {
    let pool = test_pool().await;
    let granted = create_test_agent(&pool, "granted", None).await;
    let other = create_test_agent(&pool, "other", None).await;
    let url = "http://10.0.0.5/status";
    assert!(
        guard_for(&pool, &granted.id, url).await.is_err(),
        "private host must be blocked before approval"
    );

    grant(&pool, &granted.id, "10.0.0.5", &["10.0.0.5"]).await;

    assert!(
        guard_for(&pool, &granted.id, url).await.is_ok(),
        "approved agent must reach the granted host"
    );
    assert!(
        guard_for(&pool, &other.id, url).await.is_err(),
        "grant must not leak to another agent on the same canvas"
    );
}

/// Grants the approval flow would never mint prove the hard-deny check runs
/// ahead of the grant lookup rather than beside it.
#[tokio::test]
async fn grant_never_unblocks_loopback_or_metadata() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "forger", None).await;
    for host in ["127.0.0.1", "169.254.169.254", "100.100.100.200"] {
        grant(&pool, &agent.id, host, &[host]).await;
        let err = guard_for(&pool, &agent.id, &format!("http://{host}/"))
            .await
            .expect_err("hard-denied address must reject despite a grant row");
        assert!(
            err.contains("never reachable"),
            "{host} should reject as hard-denied, got: {err}"
        );
    }
}

/// The same name resolving elsewhere (DNS rebinding) must not inherit a grant.
#[tokio::test]
async fn grant_is_pinned_to_the_resolved_address() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "pinned", None).await;
    grant(&pool, &agent.id, "10.0.0.5", &["10.0.0.5"]).await;

    assert!(guard_for(&pool, &agent.id, "http://10.0.0.5/")
        .await
        .is_ok());
    assert!(
        guard_for(&pool, &agent.id, "http://192.168.1.1/")
            .await
            .is_err(),
        "grant must not cover an address it was not approved for"
    );
}

#[tokio::test]
async fn grants_round_trip_through_the_db() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "rt", None).await;
    // Mixed case in, lowercased out, so URL-parser hosts match.
    grant(&pool, &agent.id, "NAS.Internal", &["10.1.2.3", "10.1.2.4"]).await;

    let rows = saturn::db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|g| g.host == "nas.internal"));

    grant(&pool, &agent.id, "nas.internal", &["10.1.2.3"]).await;
    let rows = saturn::db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "re-approval must be idempotent");
}

#[tokio::test]
async fn empty_grants_match_pre_approval_behavior() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "nogrants", None).await;
    assert!(agent_host_grants(&pool, &agent.id).await.is_empty());
    for url in [
        "http://10.0.0.1/",
        "http://192.168.1.1/",
        "http://172.16.0.1/",
        "http://100.64.0.1/",
    ] {
        assert!(
            guard_for(&pool, &agent.id, url).await.is_err(),
            "{url} must stay blocked with no grants on record"
        );
    }
}

/// The path agent selects whose grants apply, so a path naming an agent that
/// doesn't own the row would let a granted agent's approval reach — and
/// persist a private URL onto — someone else's integration.
#[tokio::test]
async fn integration_routes_reject_a_foreign_agent_in_the_path() {
    let (api, pool) = Api::authed().await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let stranger = create_test_agent(&pool, "stranger", None).await;
    let body = json!({
        "kind": "http",
        "name": "probe",
        "url": "https://example.com/hook",
        "method": "GET",
        "headers": {},
        "body_schema": {},
        "auth_kind": "none",
        "tool_name": "probe_tool",
        "tool_description": "probe"
    });
    let uri = format!("/api/v1/agents/{}/integrations", owner.id);
    let created = api.post(&uri, body).await.is(StatusCode::CREATED);
    let int_id = created["id"].as_str().unwrap();

    let patch = json!({"config_patch": {"kind": "http"}});
    for (method, suffix) in [
        (Method::PUT, ""),
        (Method::POST, "/test"),
        (Method::DELETE, ""),
    ] {
        let uri = format!(
            "/api/v1/agents/{}/integrations/{int_id}{suffix}",
            stranger.id
        );
        let reply = api.call(method.clone(), &uri, Some(patch.clone())).await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "{method} on a foreign agent's integration must 404"
        );
    }
}

/// Unapproved private hosts must name the tool that fixes it, or the agent has
/// no way to discover the approval path from the error alone.
#[test]
fn rejection_points_at_the_approval_tool() {
    let err = validate_url_for_ssrf("http://10.0.0.5/", &HostGrants::none())
        .expect_err("private address must reject without grants");
    assert!(
        err.contains("request_private_host"),
        "error should name the approval tool: {err}"
    );
}
