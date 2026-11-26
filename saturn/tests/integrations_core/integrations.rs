//! Tests for the `/agents/{id}/integrations` REST surface. HTTP integrations
//! run end-to-end; MCP/Schedule/Webhook are validated only at the 501 boundary.

use axum::http::{Method, StatusCode};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{
    body_json, create_test_agent, make_test_cookie, test_app_authed, test_app_with_events,
    test_pool,
};
use saturn::db;

/// Seed an http integration carrying a `credential_lookup_name` for tests.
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
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "T", None).await;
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
    let pool = crate::common::test_pool().await;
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
    // Already-set rows must not re-appear (would double-toast the UI).
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "T", None).await;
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
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;
    (app, pool, cookie, agent.id)
}

#[tokio::test]
async fn rest_watcher_detail_hides_legacy_errors_without_mutating_stored_config() {
    let (app, pool, cookie, agent_id) = setup_with_agent().await;

    async fn seed_watcher(
        pool: &sqlx::SqlitePool,
        agent_id: &str,
        last_errors_version: Option<u8>,
        last_error: &str,
    ) -> String {
        let mut config = serde_json::json!({
            "poll_command": "true",
            "interval_seconds": 60,
            "on_fire_message": "fired",
            "last_errors": [last_error],
        });
        if let Some(last_errors_version) = last_errors_version {
            config["last_errors_version"] = serde_json::json!(last_errors_version);
        }
        let config = config.to_string();
        let watcher = saturn::db::create_integration(
            pool,
            "watcher",
            "watcher",
            "legacy-error-boundary",
            &config,
            true,
            "self_only",
            "agent",
            agent_id,
        )
        .await
        .unwrap();
        saturn::db::create_agent_integration(pool, agent_id, &watcher.id)
            .await
            .unwrap();
        watcher.id
    }

    let legacy_id = seed_watcher(&pool, &agent_id, None, "omitted-secret-must-not-leak").await;
    let zero_id = seed_watcher(&pool, &agent_id, Some(0), "zero-secret-must-not-leak").await;
    let current_id = seed_watcher(&pool, &agent_id, Some(1), "safe-current-diagnostic").await;

    let legacy = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{agent_id}/integrations/{legacy_id}"),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);
    let legacy = body_json(legacy).await;
    assert_eq!(legacy["config"]["last_errors"], serde_json::json!([]));
    assert!(!legacy.to_string().contains("omitted-secret-must-not-leak"));

    let zero = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{agent_id}/integrations/{zero_id}"),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(zero.status(), StatusCode::OK);
    let zero = body_json(zero).await;
    assert_eq!(zero["config"]["last_errors"], serde_json::json!([]));
    assert!(!zero.to_string().contains("zero-secret-must-not-leak"));

    let current = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{agent_id}/integrations/{current_id}"),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(current.status(), StatusCode::OK);
    let current = body_json(current).await;
    assert_eq!(
        current["config"]["last_errors"],
        serde_json::json!(["safe-current-diagnostic"])
    );

    let stored = saturn::db::get_integration(&pool, &legacy_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.config["last_errors"],
        serde_json::json!(["omitted-secret-must-not-leak"]),
        "read boundary must not rewrite private stored legacy diagnostics"
    );
}

/// POST `/integrations` with an HTTP variant body. Returns the response.
async fn post_http_integration(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    app.clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/integrations", agent_id),
            cookie,
            &body,
        ))
        .await
        .unwrap()
}

#[tokio::test]
async fn http_integration_full_crud_round_trip() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        crate::common::http_create_body("send_thing", "https://example.com/api"),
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

    let resp = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{}/integrations", agent_id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list = body_json(resp).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], int_id);
    assert_eq!(list[0]["status"], "n_a");
    // Summary form has no `config` field.
    assert!(list[0].get("config").is_none());

    let resp = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let detail = body_json(resp).await;
    assert_eq!(detail["id"], int_id);
    assert_eq!(detail["config"]["kind"], "http");
    assert_eq!(detail["config"]["url"], "https://example.com/api");

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
            &serde_json::json!({ "name": "renamed_thing" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let updated = body_json(resp).await;
    assert_eq!(updated["name"], "renamed_thing");

    let resp = app
        .clone()
        .oneshot(crate::common::req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .clone()
        .oneshot(crate::common::get_req(
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn http_create_with_bearer_no_token_returns_credential_missing() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let mut body = crate::common::http_create_body("auth_thing", "https://example.com/api");
    body["auth_kind"] = serde_json::json!("bearer");

    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = body_json(resp).await;
    assert_eq!(created["config"]["credential_status"], "missing");
}

#[tokio::test]
async fn http_create_with_bearer_and_token_returns_credential_persistence_not_wired() {
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let mut body = crate::common::http_create_body("auth_thing", "https://example.com/api");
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
        crate::common::http_create_body("x", "https://example.com"),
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
    // REST POST stays 422 but the message points at the agent tool instead.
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
    // Same 422 contract as mcp/schedule/webhook — watchers use create_watcher.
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
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;
    let mut events_rx = events_tx.subscribe();

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("evt_thing", "https://example.com/api"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Drain until IntegrationCreated arrives — other events may fire first.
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
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("del_thing", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let mut events_rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(crate::common::req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/integrations/{}", agent.id, int_id),
            &cookie,
        ))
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
    // Test-only var allows loopback SSRF so wiremock (127.0.0.1) works.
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
        crate::common::http_create_body("echo_thing", &url),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/integrations/{}/test", agent_id, int_id),
            &cookie,
            &serde_json::json!({ "payload": { "ping": "pong" } }),
        ))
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
    // Same loopback-SSRF hatch as above (wiremock needs it).
    std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fail"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&mock)
        .await;

    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "alice").await.unwrap();
    let agent = crate::common::create_test_agent(&pool, "Test", None).await;
    let url = format!("{}/fail", mock.uri());
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent.id,
        crate::common::http_create_body("fail_thing", &url),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let mut events_rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(crate::common::req(
            Method::POST,
            &format!("/api/v1/agents/{}/integrations/{}/test", agent.id, int_id),
            &cookie,
        ))
        .await
        .unwrap();
    // Failure returns 502 with the same {ok,status,...} envelope shape.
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
    // Insert a non-HTTP integration directly (API doesn't accept these yet).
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
        .oneshot(crate::common::req(
            Method::POST,
            &format!("/api/v1/agents/{}/integrations/{}/test", agent_id, int.id),
            &cookie,
        ))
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
        crate::common::http_create_body("merge_thing", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    // Patch only the URL — other config fields should survive.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
            &serde_json::json!({
                "config_patch": { "kind": "http", "url": "https://example.com/v2" }
            }),
        ))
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
    // Forbidden headers must never persist (Host could bypass the SSRF check).
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let mut body = crate::common::http_create_body("sneaky", "https://example.com/api");
    body["headers"] = serde_json::json!({ "Authorization": "Bearer sneaky" });
    let resp = post_http_integration(&app, &cookie, &agent_id, body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_header");
}

#[tokio::test]
async fn put_rejects_forbidden_headers() {
    // PUT also blocks forbidden headers — same create-then-edit loophole as SSRF.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;
    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        crate::common::http_create_body("benign", "https://example.com/api"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
            &serde_json::json!({
                "config_patch": { "kind": "http", "headers": { "Cookie": "session=stolen" } }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_header");
}

#[tokio::test]
async fn put_tool_name_collision_with_sibling_rejected() {
    // PUT must enforce tool_name uniqueness or a collision shadows a tool.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let mut body_a = crate::common::http_create_body("a", "https://example.com/a");
    body_a["tool_name"] = serde_json::json!("foo_a");
    let resp = post_http_integration(&app, &cookie, &agent_id, body_a).await;
    assert_eq!(resp.status(), StatusCode::CREATED);

    let mut body_b = crate::common::http_create_body("b", "https://example.com/b");
    body_b["tool_name"] = serde_json::json!("foo_b");
    let resp = post_http_integration(&app, &cookie, &agent_id, body_b).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let b_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, b_id),
            &cookie,
            &serde_json::json!({
                "config_patch": { "kind": "http", "tool_name": "foo_a" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err = body_json(resp).await;
    assert_eq!(err["code"], "invalid_tool_name");
}

#[tokio::test]
async fn put_tool_name_unchanged_is_accepted() {
    // Regression: re-PUTting its own tool_name must not self-collide.
    let (app, _pool, cookie, agent_id) = setup_with_agent().await;

    let resp = post_http_integration(
        &app,
        &cookie,
        &agent_id,
        crate::common::http_create_body("only", "https://example.com/x"),
    )
    .await;
    let int_id = body_json(resp).await["id"].as_str().unwrap().to_string();

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}/integrations/{}", agent_id, int_id),
            &cookie,
            &serde_json::json!({
                "config_patch": { "kind": "http", "tool_name": "post_thing" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// DELETE of a watcher must cancel its in-flight poll immediately (not wait
/// for timeout_seconds) via the shared AppState.watcher runtime.
#[cfg(unix)]
#[tokio::test]
async fn rest_delete_watcher_cancels_in_flight_poll_subprocess() {
    watcher_delete_cancels("legacy").await;
}

#[tokio::test]
async fn global_delete_watcher_cancels_in_flight_poll_subprocess() {
    watcher_delete_cancels("global").await;
}

#[tokio::test]
async fn final_detach_watcher_cancels_in_flight_poll_subprocess() {
    watcher_delete_cancels("attachment").await;
}

async fn watcher_delete_cancels(route: &str) {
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

    let (app, pool, watcher) = crate::common::test_app_with_watcher().await;
    let cookie = make_test_cookie(&app, "deleter").await.unwrap();
    let agent = crate::common::create_test_agent(&pool, "rest-cancel", None).await;

    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("gc.pid");
    let cfg = saturn::api::integrations::WatcherConfig {
        poll_command: format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 120,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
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
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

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
        crate::common::pid_alive(pid),
        "poll subprocess must be alive before DELETE"
    );

    let resp = app
        .clone()
        .oneshot(crate::common::req(
            Method::DELETE,
            &match route {
                "global" => format!("/api/v1/integrations/{}", integration.id),
                "attachment" => format!(
                    "/api/v1/agents/{}/integrations/{}/attachment",
                    agent.id, integration.id
                ),
                _ => format!(
                    "/api/v1/agents/{}/integrations/{}",
                    agent.id, integration.id
                ),
            },
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        if route == "attachment" {
            StatusCode::OK
        } else {
            StatusCode::NO_CONTENT
        }
    );

    // Subprocess must be reaped: cancel → abort → drop → group-kill.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && crate::common::pid_alive(pid) {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !crate::common::pid_alive(pid),
        "REST DELETE must cancel the in-flight poll; pid {} survived",
        pid
    );
}

#[tokio::test]
async fn create_attached_integration_attaches_and_seeds_runtime_columns() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "owner", None).await;
    let new = db::NewAttachedIntegration {
        next_fire_at: Some(42),
        webhook_token: Some("tok-attached"),
        ..db::NewAttachedIntegration::by_agent("webhook", "hook", "{}", &agent.id)
    };
    let row = db::create_attached_integration(&pool, &new).await.unwrap();

    let attached = db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].id, row.id);
    assert_eq!(attached[0].next_fire_at, Some(42));
    let by_token = db::get_webhook_integration_by_token(&pool, "tok-attached")
        .await
        .unwrap();
    assert_eq!(by_token.map(|i| i.id), Some(row.id));
}

#[tokio::test]
async fn create_attached_integration_leaves_no_row_when_attach_fails() {
    let pool = test_pool().await;
    let new = db::NewAttachedIntegration::by_agent("http", "orphan", "{}", "no-such-agent");

    assert!(db::create_attached_integration(&pool, &new).await.is_err());
    assert!(db::list_integrations(&pool).await.unwrap().is_empty());
}
