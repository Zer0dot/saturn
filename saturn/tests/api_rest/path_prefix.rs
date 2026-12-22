//! `[api] path_prefix` mounts API (incl. SSE), webhooks and health under one
//! public prefix; bare `/health` still answers for supervisors.
use crate::common::{
    create_test_agent, test_app_with_config, test_config, Api, TEST_OPERATOR_TOKEN,
};
use axum::http::StatusCode;
use axum::Router;
use saturn::db;
use serde_json::json;

/// Logs `name` in and exchanges the operator token, both under `prefix`;
/// returns the session and the operator Set-Cookie.
async fn login_at(app: &Router, prefix: &str, name: &str) -> (Api, String) {
    let anon = Api::anon(app);
    let login = json!({ "display_name": name, "existing": true });
    let reply = anon.post(&format!("{prefix}/api/v1/login"), login).await;
    let identity = reply
        .header("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    reply.ok();
    let token = json!({ "token": TEST_OPERATOR_TOKEN });
    let uri = format!("{prefix}/api/v1/operator/session");
    let exchange = Api::new(app, &identity).post(&uri, token).await;
    let raw = exchange.header("set-cookie").to_string();
    exchange.is(StatusCode::NO_CONTENT);
    let operator = raw.split(';').next().unwrap();
    (Api::new(app, &format!("{identity}; {operator}")), raw)
}

#[tokio::test]
async fn prefixed_runtime_serves_only_under_its_prefix() {
    let mut config = test_config();
    config.api.path_prefix = "/c/work".into();
    let (app, _pool) = test_app_with_config(config).await;
    let anon = Api::anon(&app);
    for uri in ["/health", "/c/work/health"] {
        anon.get(uri).await.ok();
    }
    let login = json!({"display_name": "prefix-user", "existing": true});
    let reply = anon.post("/api/v1/login", login).await;
    reply.is(StatusCode::NOT_FOUND);

    let (user, operator) = login_at(&app, "/c/work", "prefix-user").await;
    assert!(operator.contains("Path=/c/work/api/v1"), "{operator}");
    user.get("/c/work/api/v1/agents").await.ok();
    user.get("/api/v1/agents").await.is(StatusCode::NOT_FOUND);

    // Unknown tokens answer 202 by design; the unprefixed path is unrouted.
    let reply = anon.post("/c/work/webhooks/nope", json!({})).await;
    reply.is(StatusCode::ACCEPTED);
    let reply = anon.post("/webhooks/nope", json!({})).await;
    reply.is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn default_prefix_keeps_todays_routes() {
    let (app, _pool) = test_app_with_config(test_config()).await;
    let anon = Api::anon(&app);
    anon.get("/health").await.ok();
    let reply = anon.post("/webhooks/nope", json!({})).await;
    reply.is(StatusCode::ACCEPTED);
    let login = json!({"display_name": "d", "existing": true});
    anon.post("/api/v1/login", login).await.ok();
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
    let agent = create_test_agent(&pool, "hooked", None).await;
    let cfg = json!({
        "kind": "webhook", "context_prefix": null,
        "url": "/webhooks/tok123", "last_received_at": null,
    })
    .to_string();
    let int = db::create_integration(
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
    db::set_webhook_token(&pool, &int.id, "tok123")
        .await
        .unwrap();
    db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let (user, _) = login_at(&app, "/c/work", "hookuser").await;
    let uri = format!("/c/work/api/v1/agents/{}/integrations/{}", agent.id, int.id);
    let body = user.get(&uri).await.ok();
    let url = "\"url\":\"/c/work/webhooks/tok123\"";
    assert!(body.to_string().contains(url), "{body}");

    let delivered = Api::anon(&app)
        .post("/c/work/webhooks/tok123", json!({}))
        .await;
    delivered.is(StatusCode::ACCEPTED);
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(inbox
        .iter()
        .any(|m| m.payload.contains("[trigger:webhook:")));
}
