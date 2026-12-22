//! `create_mcp_integration` REST guards and the credential collection that
//! drives `supervisor.register()` through `handle_callback_response`
//! (supervisor success/failure paths live in the MCP supervisor tests).

use crate::common::{create_test_agent, drain, test_app_with_events, test_pool, Api};
use crate::support::*;
use axum::http::StatusCode;
use saturn::db::{self, Callback, Integration, MessageSender};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;

/// A stdio MCP integration created by `agent_id`.
async fn mcp_integration(
    pool: &SqlitePool,
    agent_id: &str,
    title: &str,
    status: &str,
    command: &str,
    env_var_names: &[&str],
) -> Integration {
    let credential_status = if status == "pending_credentials" {
        "missing"
    } else {
        "n_a"
    };
    let cfg = json!({
        "kind": "mcp", "server_target": command, "server_kind": "stdio",
        "available_tools": [], "status": status, "credential_status": credential_status,
        "command": command, "args": [], "env_var_names": env_var_names,
    });
    seed_integration(pool, "mcp", title, &cfg, agent_id, &[]).await
}

/// A pending credential callback of `purpose` for integration `integration_id`.
async fn credential_callback(
    pool: &SqlitePool,
    agent_id: &str,
    purpose: &str,
    integration_id: &str,
    question: &str,
) -> Callback {
    let asker = MessageSender::Agent(agent_id.to_string());
    let callback = db::NewCallback {
        question: Some(question),
        purpose: Some(purpose),
        purpose_ref: Some(integration_id),
        ..db::NewCallback::new(&asker, None, 3600)
    };
    db::create_callback(pool, callback).await.unwrap()
}

/// `mcp_` tool names are reserved for MCP, and MCP integrations are created
/// by the agent tool, never over REST.
#[tokio::test]
async fn rest_create_rejects_mcp_prefixed_http_tools_and_kind_mcp() {
    let mut http = crate::common::http_create_body("evil", "https://example.com");
    http["tool_name"] = json!("mcp_pretend_im_mcp");
    let mcp =
        json!({"kind": "mcp", "name": "slack", "server_target": "npx", "server_kind": "stdio"});
    for (body, status, code, hint) in [
        (http, StatusCode::BAD_REQUEST, "invalid_tool_name", "mcp_"),
        (
            mcp,
            StatusCode::UNPROCESSABLE_ENTITY,
            "use_agent_tool",
            "create_mcp_integration",
        ),
    ] {
        let (api, pool) = Api::authed().await;
        let agent = create_test_agent(&pool, "owner", None).await;
        let uri = format!("/api/v1/agents/{}/integrations", agent.id);
        let error = api.post(&uri, body).await.code(status, code);
        let message = error["error"].as_str().unwrap_or_default();
        assert!(message.contains(hint), "{code}: {message}");
    }
}

#[tokio::test]
async fn list_mcp_credentials_returns_env_var_pairs_stripped_of_prefix() {
    let pool = test_pool().await;
    let user = db::create_user(&pool, "alice").await.unwrap();
    for name in [
        "mcp:int-test-list:SLACK_BOT_TOKEN",
        "mcp:int-test-list:SLACK_TEAM_ID",
        "mcp:other-int:UNRELATED_TOKEN",
    ] {
        db::create_credential(&pool, &user.id, name, b"blob".to_vec())
            .await
            .unwrap();
    }

    let creds = db::list_mcp_credentials_for_integration(&pool, "int-test-list")
        .await
        .unwrap();
    let mut names: Vec<&str> = creds.iter().map(|(n, _)| n.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        ["SLACK_BOT_TOKEN", "SLACK_TEAM_ID"],
        "scoped to one integration"
    );
}

/// Counts only pending `mcp_credential` callbacks of the one integration.
#[tokio::test]
async fn count_pending_mcp_credential_callbacks_counts_pending_mcp_purpose_only() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let count = |id: &'static str| {
        let pool = pool.clone();
        async move {
            db::count_pending_mcp_credential_callbacks(&pool, id)
                .await
                .unwrap()
        }
    };
    assert_eq!(count("int-empty").await, 0);
    let question = "Provide the value for environment variable `TOK_A`: stuff";
    let first =
        credential_callback(&pool, &agent.id, "mcp_credential", "int-counter", question).await;
    let question = "Provide the value for environment variable `TOK_B`: stuff";
    credential_callback(&pool, &agent.id, "mcp_credential", "int-counter", question).await;
    credential_callback(
        &pool,
        &agent.id,
        "integration_credential",
        "int-counter",
        "regular",
    )
    .await;

    assert_eq!(count("int-counter").await, 2);
    db::fulfill_callback(&pool, &first.id).await.unwrap();
    assert_eq!(count("int-counter").await, 1);
}

/// Each answer stores its credential and emits `IntegrationUpdated`; only the
/// last one registers. `/bin/false` fails the handshake, which proves the
/// register path ran without a real MCP server.
#[tokio::test]
async fn credential_answers_store_each_and_register_after_the_last() {
    for vars in [&["TOK_A"][..], &["TOK_A", "TOK_B"][..]] {
        let (app, pool, events) = test_app_with_events().await;
        let alice = Api::login(&app, "alice").await;
        let alice_id = db::get_user_by_name(&pool, "alice")
            .await
            .unwrap()
            .unwrap()
            .id;
        let agent = create_test_agent(&pool, "owner", None).await;
        let status = "pending_credentials";
        let int = mcp_integration(&pool, &agent.id, "slacky", status, "/bin/false", vars).await;
        db::create_agent_integration(&pool, &agent.id, &int.id)
            .await
            .unwrap();
        let mut callbacks = Vec::new();
        for var in vars {
            let question = format!(
                "Agent 'owner' wants to register MCP integration 'slacky'. Provide the value \
                 for environment variable `{var}`: from secret manager"
            );
            let purpose = "mcp_credential";
            callbacks
                .push(credential_callback(&pool, &agent.id, purpose, &int.id, &question).await);
        }
        let uri = format!("/api/v1/agents/{}/inbox", agent.id);
        let mut rx = events.subscribe();

        for (answered, (callback, var)) in callbacks.iter().zip(vars).enumerate() {
            let answer = json!({"payload": format!("{var}-VALUE"), "callback_id": callback.id});
            let reply = alice.post(&uri, answer).await;
            let status = reply.status;
            assert!(
                matches!(status, StatusCode::OK | StatusCode::CREATED),
                "{vars:?} {var}: {}",
                reply.text
            );
            let name = format!("mcp:{}:{var}", int.id);
            let stored = db::get_credential_by_name(&pool, &alice_id, &name)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{vars:?} {var}: credential stored on answer"));
            assert!(!stored.encrypted_value.is_empty(), "{vars:?} {var}");

            let pending = vars.len() - answered - 1;
            if pending > 0 {
                let remaining = db::count_pending_mcp_credential_callbacks(&pool, &int.id).await;
                assert_eq!(
                    remaining.unwrap(),
                    pending as i64,
                    "{vars:?} {var}: still pending"
                );
                let updated = drain(&mut rx).into_iter().any(|e| {
                    let SystemEvent::IntegrationUpdated { id, kind, .. } = e else {
                        return false;
                    };
                    id == int.id && kind == "mcp"
                });
                assert!(updated, "{vars:?} {var}: IntegrationUpdated on credential");
                let status = &integration_row(&pool, &int.id).await.config["status"];
                assert_eq!(
                    status, "pending_credentials",
                    "{vars:?} {var}: no register yet"
                );
            }
        }
        let after = integration_row(&pool, &int.id).await.config;
        assert_ne!(
            after["status"], "pending_credentials",
            "{vars:?}: register fired: {after}"
        );
        assert!(
            !after["last_error"].is_null(),
            "{vars:?}: failed handshake recorded: {after}"
        );
    }
}

/// A question without the backtick env-var marker is a 500, never a mis-store.
#[tokio::test]
async fn malformed_mcp_credential_question_returns_500() {
    let (app, pool, _events) = test_app_with_events().await;
    let alice = Api::login(&app, "alice").await;
    let agent = create_test_agent(&pool, "owner", None).await;
    let int = mcp_integration(
        &pool,
        &agent.id,
        "malformed",
        "pending_credentials",
        "x",
        &["TOK"],
    )
    .await;
    let question = "Please provide the credential, no markers in this question.";
    let callback = credential_callback(&pool, &agent.id, "mcp_credential", &int.id, question).await;

    let uri = format!("/api/v1/agents/{}/inbox", agent.id);
    let answer = json!({"payload": "x", "callback_id": callback.id});
    let error = StatusCode::INTERNAL_SERVER_ERROR;
    alice
        .post(&uri, answer)
        .await
        .code(error, "callback_question_unparseable");
}

/// Startup replay registers live integrations (a broken command flips them
/// to `error`) but never spawns one still waiting for credentials.
#[tokio::test]
async fn replay_registers_only_integrations_not_pending_credentials() {
    for (status, command, vars, after) in [
        (
            "pending_credentials",
            "/nonexistent-binary-xyz",
            &["TOK"][..],
            "pending_credentials",
        ),
        (
            "connected",
            "/nonexistent-binary-replay-test",
            &[][..],
            "error",
        ),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "owner", None).await;
        let int = mcp_integration(&pool, &agent.id, "replayed", status, command, vars).await;
        let supervisor = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());

        let key = crate::common::test_credential_key();
        saturn::mcp::replay_existing_integrations(pool.clone(), supervisor.clone(), key).await;

        let stored = &integration_row(&pool, &int.id).await.config["status"];
        assert_eq!(stored, after, "{status}");
        if status == "pending_credentials" {
            let spawned = supervisor.registered_count().await;
            assert_eq!(spawned, 0, "{status}: nothing spawned");
        }
    }
}
