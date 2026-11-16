//! `[api] path_prefix` mounts API (incl. SSE), webhooks and health under one
//! public prefix; bare `/health` still answers for supervisors.
use crate::common::{test_app_with_config, test_config, TEST_OPERATOR_TOKEN};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
    Router,
};
use tower::ServiceExt;

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    cookie: &str,
    body: &str,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if !cookie.is_empty() {
        request = request.header("cookie", cookie);
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

fn cookie_pair(response: &axum::response::Response) -> (String, String) {
    let raw = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    (raw.split(';').next().unwrap().to_string(), raw)
}

#[tokio::test]
async fn prefixed_runtime_serves_only_under_its_prefix() {
    let mut config = test_config();
    config.api.path_prefix = "/c/work".into();
    let (app, _pool) = test_app_with_config(config).await;

    for uri in ["/health", "/c/work/health"] {
        assert_eq!(
            send(&app, Method::GET, uri, "", "").await.status(),
            StatusCode::OK,
            "{uri}"
        );
    }

    let login_body = r#"{"display_name":"prefix-user","existing":true}"#;
    assert_eq!(
        send(&app, Method::POST, "/api/v1/login", "", login_body)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let login = send(&app, Method::POST, "/c/work/api/v1/login", "", login_body).await;
    assert_eq!(login.status(), StatusCode::OK);
    let (identity, _) = cookie_pair(&login);

    let exchange = send(
        &app,
        Method::POST,
        "/c/work/api/v1/operator/session",
        &identity,
        &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }).to_string(),
    )
    .await;
    assert_eq!(exchange.status(), StatusCode::NO_CONTENT);
    let (operator, raw) = cookie_pair(&exchange);
    assert!(raw.contains("Path=/c/work/api/v1"), "{raw}");

    let cookie = format!("{identity}; {operator}");
    let agents = send(&app, Method::GET, "/c/work/api/v1/agents", &cookie, "").await;
    assert_eq!(agents.status(), StatusCode::OK);
    assert_eq!(
        send(&app, Method::GET, "/api/v1/agents", &cookie, "")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    // Unknown tokens answer 202 by design; the unprefixed path is unrouted.
    assert_eq!(
        send(&app, Method::POST, "/c/work/webhooks/nope", "", "{}")
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        send(&app, Method::POST, "/webhooks/nope", "", "{}")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn default_prefix_keeps_todays_routes() {
    let (app, _pool) = test_app_with_config(test_config()).await;
    assert_eq!(
        send(&app, Method::GET, "/health", "", "").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        send(&app, Method::POST, "/webhooks/nope", "", "{}")
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let login = send(
        &app,
        Method::POST,
        "/api/v1/login",
        "",
        r#"{"display_name":"d","existing":true}"#,
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
}

#[test]
fn path_prefix_validation() {
    let mut api = saturn::config::ApiConfig::default();
    for ok in ["", "/c/work", "/a.b_c~d-e", "/c/x/y"] {
        api.path_prefix = ok.into();
        assert!(api.validate_path_prefix().is_ok(), "{ok:?}");
    }
    for bad in [
        "c/work", "/", "/c/", "/c//x", "/c/..", "/c/./x", "/c w", "/c?x", "/c%2f",
    ] {
        api.path_prefix = bad.into();
        assert!(api.validate_path_prefix().is_err(), "{bad:?}");
    }
}

/// Webhook rows store `/webhooks/<token>` unprefixed (pre-prefix rows stay
/// valid); the integrations API emits the routed `{prefix}/webhooks/<token>`.
#[tokio::test]
async fn stored_webhook_path_is_emitted_with_prefix() {
    let mut config = test_config();
    config.api.path_prefix = "/c/work".into();
    let (app, pool) = test_app_with_config(config).await;
    let agent = crate::common::create_test_agent(&pool, "hooked", None).await;
    let cfg = serde_json::json!({
        "kind": "webhook", "context_prefix": null,
        "url": "/webhooks/tok123", "last_received_at": null,
    })
    .to_string();
    let int = saturn::db::create_integration(
        &pool,
        "webhook",
        "webhook",
        "hook",
        &cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    saturn::db::set_webhook_token(&pool, &int.id, "tok123")
        .await
        .unwrap();
    saturn::db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let login = send(
        &app,
        Method::POST,
        "/c/work/api/v1/login",
        "",
        r#"{"display_name":"hookuser","existing":true}"#,
    )
    .await;
    let (identity, _) = cookie_pair(&login);
    let exchange = send(
        &app,
        Method::POST,
        "/c/work/api/v1/operator/session",
        &identity,
        &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }).to_string(),
    )
    .await;
    let (operator, _) = cookie_pair(&exchange);
    let cookie = format!("{identity}; {operator}");
    let response = send(
        &app,
        Method::GET,
        &format!("/c/work/api/v1/agents/{}/integrations/{}", agent.id, int.id),
        &cookie,
        "",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = crate::common::body_json(response).await;
    assert!(
        body.to_string()
            .contains("\"url\":\"/c/work/webhooks/tok123\""),
        "{body}"
    );

    let delivered = send(&app, Method::POST, "/c/work/webhooks/tok123", "", "{}").await;
    assert_eq!(delivered.status(), StatusCode::ACCEPTED);
    let inbox = saturn::db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .unwrap();
    assert!(inbox
        .iter()
        .any(|m| m.payload.contains("[trigger:webhook:")));
}
