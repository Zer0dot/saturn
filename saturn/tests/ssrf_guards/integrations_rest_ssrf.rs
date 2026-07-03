//! SSRF rejection on the REST CRUD (`POST`/`PUT .../integrations`) surface,
//! reachable by any authenticated user; agent-tool path is covered in
//! `http_integration_ssrf.rs`. Own binary/process to avoid racing
//! `tests/integrations.rs`, which sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF=1`.

use crate::common::{body_json, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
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

#[tokio::test]
async fn rest_post_rejects_aws_metadata_url() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body(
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
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("loopback", "http://127.0.0.1/admin"),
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
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("internal", "http://10.0.0.5/internal-admin"),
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

/// PUT must run the same SSRF gate — otherwise a benign integration could
/// be edited to point at cloud metadata later. The runtime gate would catch
/// the fire regardless, but fail-fast on update is the documented contract.
#[tokio::test]
async fn rest_put_rejects_url_swap_to_metadata() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;

    // example.com is IANA-reserved for docs but its A/AAAA records resolve
    // in typical environments — a reliable stand-in for a reachable host.
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("benign", "https://example.com/v1/things"),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "benign create should succeed"
    );
    let created = body_json(resp).await;
    let int_id = created["id"].as_str().unwrap().to_string();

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
