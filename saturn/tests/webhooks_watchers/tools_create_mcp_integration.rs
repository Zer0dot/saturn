//! Tests for `create_mcp_integration` + the credential-collection-driven
//! `supervisor.register()` path through `handle_callback_response`.
//! Exercised via lib/DB/HTTP surfaces (no heavy ToolContext); supervisor
//! success/failure paths live in `tests/mcp_supervisor.rs`.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::json;
use tower::ServiceExt;

#[test]
fn tool_is_registered_in_definitions_and_builtin_names() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"create_mcp_integration"),
        "create_mcp_integration must appear in builtin_tool_names()"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter()
            .any(|t| t.name.as_str() == "create_mcp_integration"),
        "create_mcp_integration must appear in get_tool_definitions()"
    );
}

#[test]
fn tool_description_carries_load_bearing_phrases() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "create_mcp_integration")
        .expect("create_mcp_integration must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    // Pins next-turn availability, tool namespacing, ask_user flow, and the
    // package-exists check (agents invent npm names, only caught at handshake).
    for phrase in [
        "mcp_<name>_",
        "next turn",
        "ask_user",
        "VERIFY THE PACKAGE EXISTS",
        "npm view",
    ] {
        assert!(
            desc.contains(phrase),
            "description must contain '{}': {}",
            phrase,
            desc
        );
    }
}

/// HTTP integrations must not mint mcp_-prefixed tools (reserved for MCP).
#[tokio::test]
async fn http_integration_tool_name_with_mcp_prefix_is_rejected_at_rest() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;

    let body = json!({
        "kind": "http",
        "name": "evil",
        "url": "https://example.com",
        "method": "POST",
        "headers": {},
        "body_schema": {},
        "auth_kind": "none",
        "tool_name": "mcp_pretend_im_mcp",
        "tool_description": "shouldn't be allowed"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/integrations", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body_json = crate::common::body_json(resp).await;
    assert_eq!(body_json["code"], "invalid_tool_name");
    assert!(
        body_json["error"].as_str().unwrap_or("").contains("mcp_"),
        "error must point at the reserved prefix: {}",
        body_json["error"]
    );
}

#[tokio::test]
async fn rest_post_for_kind_mcp_returns_422_pointing_at_agent_tool() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;

    let body = json!({
        "kind": "mcp",
        "name": "slack",
        "server_target": "npx",
        "server_kind": "stdio"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/integrations", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body_json = crate::common::body_json(resp).await;
    assert_eq!(body_json["code"], "use_agent_tool");
    assert!(body_json["error"]
        .as_str()
        .unwrap_or("")
        .contains("create_mcp_integration"));
}

#[tokio::test]
async fn list_mcp_credentials_returns_env_var_pairs_stripped_of_prefix() {
    let pool = crate::common::test_pool().await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    let int_id = "int-test-list";
    db::create_credential(
        &pool,
        &user.id,
        &format!("mcp:{}:SLACK_BOT_TOKEN", int_id),
        b"blob1".to_vec(),
    )
    .await
    .unwrap();
    db::create_credential(
        &pool,
        &user.id,
        &format!("mcp:{}:SLACK_TEAM_ID", int_id),
        b"blob2".to_vec(),
    )
    .await
    .unwrap();
    // Another integration's credential must not show up.
    db::create_credential(
        &pool,
        &user.id,
        "mcp:other-int:UNRELATED_TOKEN",
        b"nope".to_vec(),
    )
    .await
    .unwrap();

    let creds = db::list_mcp_credentials_for_integration(&pool, int_id)
        .await
        .unwrap();
    let names: Vec<&str> = creds.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"SLACK_BOT_TOKEN"));
    assert!(names.contains(&"SLACK_TEAM_ID"));
    assert!(
        !names.contains(&"UNRELATED_TOKEN"),
        "must not leak across integrations"
    );
    assert_eq!(creds.len(), 2);
}

#[tokio::test]
async fn count_pending_mcp_credential_callbacks_is_zero_when_none_pending() {
    let pool = crate::common::test_pool().await;
    let n = db::count_pending_mcp_credential_callbacks(&pool, "int-empty")
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn count_pending_mcp_credential_callbacks_decrements_on_fulfill() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "asker", None).await;
    let int_id = "int-counter";

    let cb1 = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("Provide the value for environment variable `TOK_A`: stuff"),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(int_id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();
    let _cb2 = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("Provide the value for environment variable `TOK_B`: stuff"),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(int_id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();
    // A non-mcp_credential callback for the same integration must not count.
    let _cb3 = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("regular"),
            purpose: Some("integration_credential"),
            purpose_ref: Some(int_id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();

    assert_eq!(
        db::count_pending_mcp_credential_callbacks(&pool, int_id)
            .await
            .unwrap(),
        2
    );
    db::fulfill_callback(&pool, &cb1.id).await.unwrap();
    assert_eq!(
        db::count_pending_mcp_credential_callbacks(&pool, int_id)
            .await
            .unwrap(),
        1
    );
}

/// First of two credential answers stores + emits IntegrationUpdated, but
/// must NOT register yet (status stays pending).
#[tokio::test]
async fn first_credential_answer_stores_and_emits_but_does_not_register() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();
    let alice = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();

    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    let int_cfg = json!({
        "kind": "mcp",
        "server_target": "/bin/false",
        "server_kind": "stdio",
        "available_tools": [],
        "status": "pending_credentials",
        "credential_status": "missing",
        "command": "/bin/false",
        "args": [],
        "env_var_names": ["TOK_A", "TOK_B"]
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "slacky",
        &int_cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let cb_a = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some(
                "Agent 'owner' wants to register MCP integration 'slacky'. Provide the value \
             for environment variable `TOK_A`: from secret manager",
            ),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(&int.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();
    let _cb_b = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some(
                "Agent 'owner' wants to register MCP integration 'slacky'. Provide the value \
             for environment variable `TOK_B`: also from secret manager",
            ),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(&int.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();

    let mut events_rx = events_tx.subscribe();

    let body = json!({ "payload": "TOKEN-VALUE-A", "callback_id": cb_a.id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::OK || resp.status() == StatusCode::CREATED,
        "callback answer should return 200 or 201, got {}",
        resp.status()
    );

    let stored = db::get_credential_by_name(&pool, &alice.id, &format!("mcp:{}:TOK_A", int.id))
        .await
        .unwrap()
        .expect("credential row must exist after answer");
    assert!(!stored.encrypted_value.is_empty());

    let remaining = db::count_pending_mcp_credential_callbacks(&pool, &int.id)
        .await
        .unwrap();
    assert_eq!(remaining, 1, "one credential still pending");

    let mut saw_updated = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
    while std::time::Instant::now() < deadline && !saw_updated {
        match tokio::time::timeout(std::time::Duration::from_millis(20), events_rx.recv()).await {
            Ok(Ok(SystemEvent::IntegrationUpdated { id, kind, .. }))
                if id == int.id && kind == "mcp" =>
            {
                saw_updated = true;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(
        saw_updated,
        "IntegrationUpdated must fire on credential collected"
    );

    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(
        after.config.get("status").and_then(|v| v.as_str()),
        Some("pending_credentials"),
        "register must NOT fire until the LAST credential is in"
    );
}

/// LAST credential answer fires register; /bin/false fails the handshake,
/// proving the register path end-to-end without a real MCP server.
#[tokio::test]
async fn last_credential_answer_triggers_register_and_status_flips() {
    let (app, pool, _events_tx) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    let int_cfg = json!({
        "kind": "mcp",
        "server_target": "/bin/false",
        "server_kind": "stdio",
        "available_tools": [],
        "status": "pending_credentials",
        "credential_status": "missing",
        "command": "/bin/false",
        "args": [],
        "env_var_names": ["TOK_A"]
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "doomed",
        &int_cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some(
                "Agent 'owner' wants to register MCP integration 'doomed'. Provide the value \
             for environment variable `TOK_A`: get it",
            ),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(&int.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();

    let body = json!({ "payload": "TOK_A_VALUE", "callback_id": cb.id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::OK || resp.status() == StatusCode::CREATED,
        "callback answer should return 200 or 201, got {}",
        resp.status()
    );

    // Key invariant: pending_credentials must be gone (register attempted);
    // exact status may be error or, rarely, still-in-flight connecting.
    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    let status = after
        .config
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_ne!(
        status, "pending_credentials",
        "after the last credential, status must NOT remain pending_credentials (register fired)"
    );
    // /bin/false exits immediately → handshake fails → last_error populated.
    assert!(
        after
            .config
            .get("last_error")
            .map(|v| !v.is_null())
            .unwrap_or(false),
        "register against /bin/false should populate last_error: {:?}",
        after.config
    );
}

/// Missing the backtick env-var marker must 500, not silently mis-store.
#[tokio::test]
async fn malformed_mcp_credential_question_returns_500() {
    let (app, pool, _events) = crate::common::test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    let int_cfg = json!({
        "kind": "mcp", "server_target": "x", "server_kind": "stdio",
        "available_tools": [], "status": "pending_credentials",
        "credential_status": "missing", "command": "x", "args": [], "env_var_names": ["TOK"]
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "malformed",
        &int_cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            // No backticks → extract_mcp_env_var_name returns None.
            question: Some("Please provide the credential, no markers in this question."),
            purpose: Some("mcp_credential"),
            purpose_ref: Some(&int.id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 3600)
        },
    )
    .await
    .unwrap();

    let body = json!({ "payload": "x", "callback_id": cb.id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body_json = crate::common::body_json(resp).await;
    assert_eq!(body_json["code"], "callback_question_unparseable");
}

/// Replay must NOT spawn processes for pending_credentials integrations
/// (still need user input).
#[tokio::test]
async fn replay_skips_pending_credentials_integrations() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    // Broken command: if replay spawned it, status would flip to `error`.
    let int_cfg = json!({
        "kind": "mcp", "server_target": "x", "server_kind": "stdio",
        "available_tools": [],
        "status": "pending_credentials",
        "credential_status": "missing",
        "command": "/nonexistent-binary-xyz",
        "args": [], "env_var_names": ["TOK"]
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "pending",
        &int_cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();

    let supervisor = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());
    let credential_key = crate::common::test_credential_key();

    saturn::mcp::replay_existing_integrations(pool.clone(), supervisor.clone(), credential_key)
        .await;

    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(
        after.config.get("status").and_then(|v| v.as_str()),
        Some("pending_credentials"),
        "replay must NOT touch a pending_credentials integration"
    );
    assert_eq!(supervisor.registered_count().await, 0);
}

/// Non-pending integrations DO register on replay; a broken command flips
/// status to error, proving supervisor.register() actually fired.
#[tokio::test]
async fn replay_attempts_register_for_non_pending_integrations() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    let int_cfg = json!({
        "kind": "mcp", "server_target": "x", "server_kind": "stdio",
        "available_tools": [],
        "status": "connected",  // simulating a previously-online integration
        "credential_status": "n_a",
        "command": "/nonexistent-binary-replay-test",
        "args": [], "env_var_names": []
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "mcp",
        "mcp",
        "broken",
        &int_cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();

    let supervisor = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());
    let credential_key = crate::common::test_credential_key();

    saturn::mcp::replay_existing_integrations(pool.clone(), supervisor, credential_key).await;

    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(
        after.config.get("status").and_then(|v| v.as_str()),
        Some("error"),
        "register against /nonexistent-binary should flip status to error"
    );
}
