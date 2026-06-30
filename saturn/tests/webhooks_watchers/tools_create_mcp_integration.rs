//! Tests for Stream 4d — `create_mcp_integration` agent tool + the
//! credential-collection-driven `supervisor.register()` path it triggers
//! through `handle_callback_response`.
//!
//! Strategy: skip ToolContext construction (heavy) and test via the same
//! surfaces used in production:
//! - **Lib-level**: tool registration + description guards + the
//!   `validate_tool_name` reservation.
//! - **DB-level**: helper queries (`list_mcp_credentials_for_integration`,
//!   `count_pending_mcp_credential_callbacks`).
//! - **HTTP-level**: post a callback answer through the existing inbox API
//!   and assert the side effects (credential row created, IntegrationUpdated
//!   emitted, status mirrored). The `mcp_credential` purpose is wired into
//!   `handle_callback_response`; this is the load-bearing path.
//! - **Supervisor success/failure paths** are covered in
//!   `tests/mcp_supervisor.rs` against the in-process fake server, so we
//!   don't repeat that work here.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::json;
use tower::ServiceExt;

// =============================================================================
// Tool surface: registration + description
// =============================================================================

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
    // The agent has to know:
    //   - tools become available NEXT TURN, so end the current one
    //   - tools are namespaced under `mcp_<name>_` so they can predict names
    //   - the user is asked via ask_user (not asked-in-text)
    //   - VERIFY THE PACKAGE EXISTS before calling — observed failure mode
    //     where agents guess npm package names that don't exist, hit
    //     handshake failure, and only then realize the package was made up
    //   - `npm view` is the cheap-and-cheap verification primitive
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

// =============================================================================
// Reserved prefix in validate_tool_name (HTTP-side guard)
// =============================================================================

/// HTTP integrations must NOT mint a tool starting with `mcp_` — that prefix
/// is owned by the MCP dispatch path. Verified via the public REST POST
/// path which calls `tools::validate_tool_name`.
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

// =============================================================================
// REST POST returns 422 with "use_agent_tool" message
// =============================================================================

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

// =============================================================================
// DB helpers: deterministic-name credential layout + pending counter
// =============================================================================

#[tokio::test]
async fn list_mcp_credentials_returns_env_var_pairs_stripped_of_prefix() {
    let pool = crate::common::test_pool().await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    let int_id = "int-test-list";
    // Two credentials under the deterministic naming convention.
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
    // A different integration's credential should NOT show up.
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

    // Two pending mcp_credential callbacks for this integration.
    let cb1 = db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Provide the value for environment variable `TOK_A`: stuff"),
        None,
        None,
        Some("mcp_credential"),
        Some(int_id),
    )
    .await
    .unwrap();
    let _cb2 = db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Provide the value for environment variable `TOK_B`: stuff"),
        None,
        None,
        Some("mcp_credential"),
        Some(int_id),
    )
    .await
    .unwrap();
    // A non-mcp_credential callback for the same integration must NOT count.
    let _cb3 = db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("regular"),
        None,
        None,
        Some("integration_credential"),
        Some(int_id),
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

// =============================================================================
// End-to-end credential collection: callback handler path
// =============================================================================

/// Seed an MCP integration row + 2 mcp_credential callbacks. Answer the FIRST
/// callback. Verify:
/// - credential row written under deterministic name
/// - remaining pending count decremented to 1
/// - IntegrationUpdated emitted
/// - integration status NOT changed (still pending_credentials)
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
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some(
            "Agent 'owner' wants to register MCP integration 'slacky'. Provide the value \
             for environment variable `TOK_A`: from secret manager",
        ),
        None,
        None,
        Some("mcp_credential"),
        Some(&int.id),
    )
    .await
    .unwrap();
    let _cb_b = db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some(
            "Agent 'owner' wants to register MCP integration 'slacky'. Provide the value \
             for environment variable `TOK_B`: also from secret manager",
        ),
        None,
        None,
        Some("mcp_credential"),
        Some(&int.id),
    )
    .await
    .unwrap();

    let mut events_rx = events_tx.subscribe();

    // Answer the first callback.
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

    // 1. Credential row written under `mcp:{int_id}:TOK_A`.
    let stored = db::get_credential_by_name(&pool, &alice.id, &format!("mcp:{}:TOK_A", int.id))
        .await
        .unwrap()
        .expect("credential row must exist after answer");
    assert!(!stored.encrypted_value.is_empty());

    // 2. Pending count decremented.
    let remaining = db::count_pending_mcp_credential_callbacks(&pool, &int.id)
        .await
        .unwrap();
    assert_eq!(remaining, 1, "one credential still pending");

    // 3. IntegrationUpdated emitted with kind=mcp.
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

    // 4. Integration status unchanged — register did NOT fire.
    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(
        after.config.get("status").and_then(|v| v.as_str()),
        Some("pending_credentials"),
        "register must NOT fire until the LAST credential is in"
    );
}

/// When the LAST mcp_credential callback fulfills, register fires. We use
/// `command = "/bin/false"` which exits immediately, so the handshake fails
/// and the supervisor flips `config.status = "error"`. This proves the
/// register path is exercised end-to-end without requiring an actual
/// MCP server in CI.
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
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some(
            "Agent 'owner' wants to register MCP integration 'doomed'. Provide the value \
             for environment variable `TOK_A`: get it",
        ),
        None,
        None,
        Some("mcp_credential"),
        Some(&int.id),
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

    // Status must have flipped to either `error` (handshake fail — most
    // likely) or `connecting` (still in flight — extremely unlikely on `/bin/false`)
    // — the key invariant is that `pending_credentials` is gone, meaning
    // register was attempted.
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
    // /bin/false exits immediately; rmcp handshake will fail. last_error
    // should be populated.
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

// =============================================================================
// Negative path: malformed callback question
// =============================================================================

/// If a `mcp_credential` callback's question text doesn't carry the
/// backtick-bracketed env var marker, `handle_callback_response` 500s rather
/// than silently storing under a wrong name. Guard against future refactors
/// of the question format.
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
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        // No backticks → extract_mcp_env_var_name returns None.
        Some("Please provide the credential, no markers in this question."),
        None,
        None,
        Some("mcp_credential"),
        Some(&int.id),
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

// =============================================================================
// Replay: skip-pending-credentials integrations
// =============================================================================

/// `replay_existing_integrations` must NOT spawn child processes for MCP
/// integrations whose status is `pending_credentials` — those rows still
/// need user input and would error otherwise.
#[tokio::test]
async fn replay_skips_pending_credentials_integrations() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;
    // pending integration with a deliberately broken command — if replay
    // tried to spawn it, status would flip to `error`, which is what we
    // assert AGAINST.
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

/// Replay attempts to register integrations that aren't in
/// `pending_credentials`. With a broken command the register fails and the
/// status flips to `error` — this proves the replay path actually fires
/// `supervisor.register()`.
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
