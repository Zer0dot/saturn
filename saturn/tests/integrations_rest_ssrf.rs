//! SSRF rejection on the REST CRUD surface for HTTP integrations.
//!
//! The agent-tool path (`create_http_integration` / `update_http_integration`)
//! is covered in `tests/http_integration_ssrf.rs`. This file pins the parallel
//! REST surface — `POST /agents/{id}/integrations` (HTTP variant) and `PUT
//! /agents/{id}/integrations/{int_id}` — which is reachable by any
//! authenticated user. Surfaced by the 2026-05-12 post-ship adversarial audit
//! as a 5th call path the original spec missed.
//!
//! Own binary (= own process) so the rejection assertions don't race with
//! tests in `tests/integrations.rs` that set `SATURN_TEST_ALLOW_LOOPBACK_SSRF=1`
//! to exercise wiremock-loopback happy paths.

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{body_json, test_app_authed};
use tower::ServiceExt;

async fn post_http_integration(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/integrations", agent_id))
                .header("content-type", "application/json")
                .header("Cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn put_http_integration(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    int_id: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn http_create_body(name: &str, url: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": "http",
        "name": name,
        "url": url,
        "method": "POST",
        "headers": {},
        "body_schema": { "type": "object" },
        "auth_kind": "none",
        "tool_name": "post_thing",
        "tool_description": "Post a thing"
    })
}

#[tokio::test]
async fn rest_post_rejects_aws_metadata_url() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body(
            "leak",
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    let msg = body["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("URL rejected") && msg.contains("169.254.169.254"),
        "expected URL-rejection error citing the metadata IP, got: {}",
        msg
    );
}

#[tokio::test]
async fn rest_post_rejects_loopback_url() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("loopback", "http://127.0.0.1/admin"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    let msg = body["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("URL rejected") && msg.contains("127.0.0.1"),
        "expected URL-rejection error citing the loopback IP, got: {}",
        msg
    );
}

#[tokio::test]
async fn rest_post_rejects_rfc1918_url() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("internal", "http://10.0.0.5/internal-admin"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    let msg = body["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("URL rejected") && msg.contains("10.0.0.5"),
        "expected URL-rejection error citing the RFC1918 IP, got: {}",
        msg
    );
}

/// `PUT /agents/{id}/integrations/{int_id}` must run the same SSRF gate. An
/// agent (or user via REST) could otherwise create a benign integration then
/// edit the URL to point at cloud metadata. The runtime gate catches the
/// fire, but fail-fast on the update is the documented contract.
#[tokio::test]
async fn rest_put_rejects_url_swap_to_metadata() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = common::create_test_agent(&pool, "Test", None).await;

    // Step 1: create a benign integration (this part should succeed).
    // Use a host we know resolves on this machine — `example.com` is
    // IANA-reserved for documentation but its A/AAAA records resolve in
    // typical environments.
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("benign", "https://example.com/v1/things"),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "benign create should succeed"
    );
    let created = body_json(resp).await;
    let int_id = created["id"].as_str().unwrap().to_string();

    // Step 2: try to PUT the URL to cloud metadata. Must be rejected.
    let patch = serde_json::json!({
        "config_patch": {
            "kind": "http",
            "url": "http://169.254.169.254/latest/meta-data/"
        }
    });
    let resp = put_http_integration(&app, &cookie, &agent.id, &int_id, patch).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    let msg = body["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("URL rejected") && msg.contains("169.254.169.254"),
        "expected URL-rejection error citing the metadata IP, got: {}",
        msg
    );
}
