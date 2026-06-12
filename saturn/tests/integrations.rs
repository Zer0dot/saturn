//! Tests for the `/agents/{id}/integrations` REST surface (Stream 3).
//! HTTP integrations are exercised end-to-end; MCP/Schedule/Webhook are
//! exercised only at the validation boundary (`POST` returns 501).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::{body_json, make_test_cookie, test_app_authed, test_app_with_events};

/// Spawn a fresh authed app + agent, return everything tests need.
/// Seed a kind='http' integration carrying a `credential_lookup_name`
/// pointing at the given credential name. Used for the
/// upgrade-companion-on-credential-land tests below.
async fn seed_http_with_lookup_name(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    lookup_name: &str,
    initial_status: &str,
) -> String {
    let config = serde_json::json!({
        "url": "https://example.test",
        "method": "GET",
        "headers": {},
        "body_schema": {"type": "object"},
        "auth_kind": "url_inline",
        "credential_lookup_name": lookup_name,
        "credential_status": initial_status,
        "tool_name": format!("test_tool_{}", uuid::Uuid::new_v4()),
        "tool_description": "test",
    })
    .to_string();
    let int = saturn::db::create_integration(
        pool,
        "http",
        "http",
        "telegram",
        &config,
        true,
        "self_only",
        "agent",
        agent_id,
    )
    .await
    .unwrap();
    saturn::db::create_agent_integration(pool, agent_id, &int.id)
        .await
        .unwrap();
    int.id
}

#[tokio::test]
async fn upgrade_companion_http_flips_missing_to_set_when_credential_lands() {
    // Regression: catalog telegram install creates HTTP integration with
    // credential_lookup_name="watcher:<id>:TELEGRAM_BOT_TOKEN" and
    // credential_status="missing". Once the watcher's credential is
    // collected, the helper must flip the HTTP integration's status.
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "T", None).await;
    let lookup = "watcher:fake-watcher-id:TELEGRAM_BOT_TOKEN";
    let http_id = seed_http_with_lookup_name(&pool, &agent.id, lookup, "missing").await;

    let upgraded = saturn::db::upgrade_http_integrations_for_credential_lookup(&pool, lookup)
        .await
        .unwrap();
    assert_eq!(upgraded, vec![http_id.clone()]);

    let row = saturn::db::get_integration(&pool, &http_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.config.get("credential_status").and_then(|v| v.as_str()),
        Some("set"),
        "credential_status must flip to 'set' after the matching credential lands"
    );
}

#[tokio::test]
async fn upgrade_companion_http_is_noop_when_nothing_matches() {
    let pool = common::test_pool().await;
    let upgraded = saturn::db::upgrade_http_integrations_for_credential_lookup(
        &pool,
        "watcher:does-not-exist:TOKEN",
    )
    .await
    .unwrap();
    assert!(upgraded.is_empty());
}

#[tokio::test]
async fn upgrade_companion_http_skips_already_set_rows() {
    // Defense against double-emit on credential re-collection: an HTTP
    // integration already marked "set" shouldn't be returned as
    // newly-upgraded (the visualizer would render a redundant toast).
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "T", None).await;
    let lookup = "watcher:w-1:T";
    let _http_id = seed_http_with_lookup_name(&pool, &agent.id, lookup, "set").await;

    let upgraded = saturn::db::upgrade_http_integrations_for_credential_lookup(&pool, lookup)
        .await
        .unwrap();
    assert!(
        upgraded.is_empty(),
        "rows already at credential_status='set' must not be returned"
    );
}

async fn setup_with_agent() -> (axum::Router, sqlx::SqlitePool, String, String) {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = common::create_test_agent(&pool, "Test", None).await;
    (app, pool, cookie, agent.id)
}

/// POST `/integrations` with an HTTP variant body. Returns the response.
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
async fn http_integration_full_crud_round_trip() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    // CREATE
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        http_create_body("send_thing", "https://example.com/api"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    let int_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["kind"], "http");
    assert_eq!(created["name"], "send_thing");
    assert_eq!(created["scope"], "self_only");
    assert!(created["created_by"].is_object());
    assert!(created["created_by_agent"].is_null());
    assert_eq!(created["config"]["kind"], "http");
    assert_eq!(created["config"]["credential_status"], "n_a"); // auth_kind=none

    // LIST
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/agents/{}/integrations", agent_id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list = body_json(resp).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], int_id);
    assert_eq!(list[0]["status"], "n_a");
    // Summary form has no `config` field.
    assert!(list[0].get("config").is_none());

    // GET DETAIL
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail = body_json(resp).await;
    assert_eq!(detail["id"], int_id);
    assert_eq!(detail["config"]["kind"], "http");
    assert_eq!(detail["config"]["url"], "https://example.com/api");

    // PUT (rename)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({ "name": "renamed_thing" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let updated = body_json(resp).await;
    assert_eq!(updated["name"], "renamed_thing");

    // DELETE
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Confirm deletion
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn http_create_with_bearer_no_token_returns_credential_missing() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let mut body = http_create_body("auth_thing", "https://example.com/api");
    body["auth_kind"] = serde_json::json!("bearer");

    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    assert_eq!(created["config"]["credential_status"], "missing");
}

#[tokio::test]
async fn http_create_with_bearer_and_token_returns_credential_persistence_not_wired() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let mut body = http_create_body("auth_thing", "https://example.com/api");
    body["auth_kind"] = serde_json::json!("bearer");
    body["credential_token"] = serde_json::json!("tok-123");

    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "credential_persistence_not_wired");
}

#[tokio::test]
async fn create_for_unknown_agent_returns_404() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = post_http_integration(
        &app,
        &cookie,
        "no-such-agent",
        http_create_body("x", "https://example.com"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_mcp_returns_422() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let body = serde_json::json!({
        "kind": "mcp",
        "name": "slack",
        "server_target": "npx @modelcontextprotocol/server-slack",
        "server_kind": "stdio"
    });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err = body_json(resp).await;
    // Stream 4d shipped — REST POST stays 422 but the message now points at
    // the agent tool (visualizer-driven creation is a follow-on stream).
    assert_eq!(err["code"], "use_agent_tool");
}

#[tokio::test]
async fn create_schedule_returns_422() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let body = serde_json::json!({
        "kind": "schedule",
        "name": "morning",
        "cron": "0 8 * * *",
        "message": "weather plz"
    });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn create_webhook_returns_422() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let body = serde_json::json!({
        "kind": "webhook",
        "name": "inbound"
    });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn create_watcher_returns_422() {
    // Mirrors the mcp/schedule/webhook 422 contract. Watcher integrations
    // are created via the `create_watcher` agent tool (Stream watchers),
    // not REST.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let body = serde_json::json!({
        "kind": "watcher",
        "name": "tg",
        "poll_command": "curl -sS https://api.telegram.org/...",
        "interval_seconds": 0,
        "on_fire_message": "New: {stdout}"
    });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "use_agent_tool");
    assert!(
        err["error"].as_str().unwrap().contains("create_watcher"),
        "422 message must point at the agent tool: {}",
        err["error"]
    );
}

#[tokio::test]
async fn integration_created_event_is_emitted() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = common::create_test_agent(&pool, "Test", None).await;
    let mut events_rx = events_tx.subscribe();

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("evt_thing", "https://example.com/api"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Consume events until we find the one we care about. (Other events like
    // user.logged_in might fire ahead of this one — drain through.)
    let event = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        loop {
            match events_rx.recv().await {
                Ok(saturn::events::SystemEvent::IntegrationCreated {
                    agent_id, kind, by, ..
                }) => return Some((agent_id, kind, by)),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    })
    .await
    .unwrap();
    let (event_agent, event_kind, by) = event.expect("IntegrationCreated event");
    assert_eq!(event_agent, agent.id);
    assert_eq!(event_kind, "http");
    assert!(matches!(by, saturn::events::IntegrationActor::User(_)));
}

#[tokio::test]
async fn integration_deleted_event_is_emitted() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("del_thing", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let mut events_rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent.id, int_id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let event = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        loop {
            match events_rx.recv().await {
                Ok(saturn::events::SystemEvent::IntegrationDeleted {
                    id, agent_id, kind, ..
                }) => return Some((id, agent_id, kind)),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    })
    .await
    .unwrap();
    let (event_int, event_agent, event_kind) = event.expect("IntegrationDeleted event");
    assert_eq!(event_int, int_id);
    assert_eq!(event_agent, agent.id);
    assert_eq!(event_kind, "http");
}

#[tokio::test]
async fn test_endpoint_hits_real_server_and_returns_status() {
    // wiremock binds to 127.0.0.1, which the SSRF guard normally rejects.
    // The test-only env hatch in `validate_url_for_ssrf` lets loopback through
    // while the production binary keeps the guard enabled.
    std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let url = format!("{}/echo", mock.uri());
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        http_create_body("echo_thing", &url),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}/test",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({ "payload": { "ping": "pong" } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let result = body_json(resp).await;
    assert_eq!(result["ok"], true);
    assert_eq!(result["status"], 200);
    assert_eq!(result["body_preview"], "ok");
}

#[tokio::test]
async fn test_endpoint_emits_event_on_failure() {
    // See `test_endpoint_hits_real_server_and_returns_status` for why this is
    // required — wiremock listens on 127.0.0.1 and the SSRF guard would
    // otherwise reject the upstream URL before any HTTP call is made.
    std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fail"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&mock)
        .await;

    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = common::create_test_agent(&pool, "Test", None).await;
    let url = format!("{}/fail", mock.uri());
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        http_create_body("fail_thing", &url),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let mut events_rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}/test",
                    agent.id, int_id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Failure now returns 502 with a `{ok, status, ...}` envelope; the prior
    // contract was 200 + `{ok: false}`. The body shape remained the same.
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let result = body_json(resp).await;
    assert_eq!(result["ok"], false);
    assert_eq!(result["status"], 500);

    let event = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        loop {
            match events_rx.recv().await {
                Ok(saturn::events::SystemEvent::IntegrationTestFailed {
                    id,
                    agent_id,
                    kind,
                    ..
                }) => return Some((id, agent_id, kind)),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    })
    .await
    .unwrap();
    let (event_int, event_agent, event_kind) = event.expect("IntegrationTestFailed event");
    assert_eq!(event_int, int_id);
    assert_eq!(event_agent, agent.id);
    assert_eq!(event_kind, "http");
}

#[tokio::test]
async fn test_endpoint_rejects_non_http_kind() {
    // To exercise this path we need a non-HTTP integration in the DB. Insert
    // one directly via the db layer (the API doesn't accept these yet).
    let (app, pool, cookie, agent_id) = setup_with_agent().await;
    let int = saturn::db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "morning",
        &serde_json::json!({
            "cron": "0 8 * * *",
            "message": "hi",
            "enabled": true
        })
        .to_string(),
        true,
        "self_only",
        "user",
        "any-user",
    )
    .await
    .unwrap();
    saturn::db::create_agent_integration(&pool, &agent_id, &int.id)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}/test",
                    agent_id, int.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "unsupported_kind");
}

#[tokio::test]
async fn put_partial_config_patch_merges() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        http_create_body("merge_thing", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    // Patch only the URL — other config fields should survive.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({
                        "config_patch": { "kind": "http", "url": "https://example.com/v2" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let merged = body_json(resp).await;
    assert_eq!(merged["config"]["url"], "https://example.com/v2");
    assert_eq!(merged["config"]["method"], "POST"); // preserved
    assert_eq!(merged["config"]["tool_name"], "post_thing"); // preserved
}

#[tokio::test]
async fn post_rejects_forbidden_headers() {
    // Authorization/Cookie/Host/Proxy-* must never enter stored config —
    // secrets go through the credential flow, and Host would re-route past
    // the SSRF guard's URL-host validation.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let mut body = http_create_body("sneaky", "https://example.com/api");
    body["headers"] = serde_json::json!({ "Authorization": "Bearer sneaky" });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_header");
}

#[tokio::test]
async fn put_rejects_forbidden_headers() {
    // Update must not be the create-benign-then-edit-malicious loophole for
    // headers, same as the existing SSRF gate on URL updates.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        http_create_body("benign", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({
                        "config_patch": { "kind": "http", "headers": { "Cookie": "session=stolen" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_header");
}

#[tokio::test]
async fn put_tool_name_collision_with_sibling_rejected() {
    // PUT must run the same per-agent tool_name uniqueness check the POST path
    // runs via `validate_http_integration_tool_name`. Without it, two HTTP
    // integrations on one agent could end up sharing a tool_name and the
    // second would silently shadow the first in the LLM dispatch table.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    // Create A with tool_name "foo_a".
    let mut body_a = http_create_body("a", "https://example.com/a");
    body_a["tool_name"] = serde_json::json!("foo_a");
    let resp = post_http_integration(&app, &cookie, &agent_id, body_a).await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Create B with tool_name "foo_b".
    let mut body_b = http_create_body("b", "https://example.com/b");
    body_b["tool_name"] = serde_json::json!("foo_b");
    let resp = post_http_integration(&app, &cookie, &agent_id, body_b).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let b_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    // PUT B with tool_name "foo_a" → must be rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/api/v1/agents/{}/integrations/{}", agent_id, b_id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({
                        "config_patch": { "kind": "http", "tool_name": "foo_a" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_tool_name");
}

#[tokio::test]
async fn put_tool_name_unchanged_is_accepted() {
    // Regression: re-PUTting an integration's own current tool_name must not
    // be falsely flagged as a self-collision. The per-agent uniqueness check
    // only applies when the value actually changes.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        http_create_body("only", "https://example.com/x"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent_id, int_id
                ))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(
                    serde_json::json!({
                        "config_patch": { "kind": "http", "tool_name": "post_thing" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// `kill -0 <pid>` exits 0 while the process exists, nonzero once it's gone.
#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The REST `DELETE` of a watcher integration must cancel its in-flight poll so
/// the subprocess tree is reaped now, not after `timeout_seconds`. Proves the
/// `AppState.watcher` the handler cancels on is the SAME runtime the poll was
/// spawned on (shared Arc maps), and that the delete handler actually invokes
/// `cancel`.
#[cfg(unix)]
#[tokio::test]
async fn rest_delete_watcher_cancels_in_flight_poll_subprocess() {
    for bin in ["bash", "kill"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: {} unavailable on PATH", bin);
            return;
        }
    }

    let (app, pool, watcher) = common::test_app_with_watcher().await;
    let cookie = make_test_cookie(&app, "deleter").await.unwrap();
    let agent = common::create_test_agent(&pool, "rest-cancel", None).await;

    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("gc.pid");
    let cfg = saturn::api::integrations::WatcherConfig {
        poll_command: format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 120,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    };
    let config_str = serde_json::to_string(&cfg).unwrap();
    let integration = saturn::db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "rest-cancel-w",
        &config_str,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    saturn::db::create_agent_integration(&pool, &agent.id, &integration.id)
        .await
        .unwrap();
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(chrono::Utc::now().timestamp())
        .bind(&integration.id)
        .execute(&pool)
        .await
        .unwrap();

    // Spawn the poll on the runtime AppState holds (the shared instance).
    let config = {
        let mut c = saturn::config::Config::default();
        c.workspace.enabled = false;
        std::sync::Arc::new(c)
    };
    let sandbox = std::sync::Arc::new(saturn::tools::sandbox::SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    });
    let (events_tx, _rx) = tokio::sync::broadcast::channel(64);
    watcher
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &common::test_credential_key(),
        )
        .await
        .expect("tick");

    // Wait for the poll subprocess to start.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if pidfile.exists()
            && !std::fs::read_to_string(&pidfile)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("poll must record its subprocess pid")
        .trim()
        .parse()
        .expect("pid parses");
    assert!(
        pid_alive(pid),
        "poll subprocess must be alive before DELETE"
    );

    // DELETE the watcher via REST — the wiring under test.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent.id, integration.id
                ))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // The subprocess must be reaped (cancel → abort → drop → group-kill).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && pid_alive(pid) {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !pid_alive(pid),
        "REST DELETE must cancel the in-flight poll; pid {} survived",
        pid
    );
}
