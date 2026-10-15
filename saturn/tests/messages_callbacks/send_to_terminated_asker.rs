//! A response to a terminated asker must never land in its inbox. The
//! terminate sweep fails the pending ask (respond then errors on the CAS);
//! the residual race — asker terminated after the fulfill CAS — is closed by
//! the liveness-conditional CallbackResponse insert.

use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db::{self, MessageSender};
use saturn::mcp::{McpSpawnConfig, McpSupervisor};
use saturn::skills::sync_wait;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use saturn::watcher::WatcherRuntime;
use serde_json::json;
use std::collections::HashMap;
use tokio::sync::broadcast;

use crate::common::{create_test_agent, test_pool};

async fn pending_ask(pool: &sqlx::SqlitePool, asker_id: &str, responder_id: &str) -> db::Callback {
    db::create_callback(
        pool,
        &MessageSender::Agent(asker_id.to_string()),
        Some(responder_id),
        60,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap()
}

macro_rules! tool_ctx {
    ($ctx:ident, $pool:expr, $agent_id:expr, $tx:expr) => {
        let config = Config::default();
        let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
        let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
        let protected_paths = saturn::tools::protected::ProtectedPaths::default();
        let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
        let mcp = McpSupervisor::new($pool.clone(), McpSpawnConfig::default());
        let watcher_runtime = WatcherRuntime::new();
        let interrupt_map = saturn::InterruptMap::default();
        let sync_parked = sync_wait::new_parked();
        let injected_integrations = Vec::new();
        let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();
        let $ctx = ToolContext {
            pool: $pool,
            agent_id: $agent_id,
            config: &config.tools,
            workspace: &config.workspace,
            limits: &config.limits,
            skills: &config.skills,
            mcp_config: &config.mcp,
            api: &config.api,
            events: $tx,
            sandbox: &sandbox,
            protected_paths: &protected_paths,
            uploads_dir: "data/uploads",
            injected_integrations: &injected_integrations,
            resolved_tiers: &resolved_tiers,
            workspace_dir: None,
            shared_dir: None,
            github: None,
            github_config: &config.github,
            credential_key: &credential_key,
            mcp: &mcp,
            demos: Default::default(),
            mcp_namespace_map: &mcp_namespace_map,
            ephemeral_parent_id: None,
            is_skill_scout: false,
            interrupt_map: &interrupt_map,
            sync_parked: &sync_parked,
            watcher_runtime: &watcher_runtime,
        };
    };
}

#[tokio::test]
async fn respond_after_asker_terminated_errors_and_delivers_nothing() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = pending_ask(&pool, &asker.id, &responder.id).await;

    let (tx, _rx) = broadcast::channel(64);
    saturn::lifecycle::terminate(
        &pool,
        &tx,
        &saturn::config::WorkspaceConfig::default(),
        &crate::common::empty_interrupt_map(),
        &asker.id,
        "forced",
    )
    .await
    .unwrap();

    tool_ctx!(ctx, &pool, &responder.id, &tx);
    let result = execute_tool(
        &ctx,
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "answer" }),
    )
    .await;

    assert!(
        matches!(result, ToolResult::Error(_)),
        "responding to a failed callback must error, not deliver"
    );
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    assert!(
        !inbox
            .iter()
            .any(|m| m.msg_type == db::MessageType::CallbackResponse),
        "no CallbackResponse may reach the terminated asker's inbox"
    );
}

#[tokio::test]
async fn callback_response_skips_recipient_terminated_after_cas() {
    // Simulate the residual race: the asker is flipped to terminated without
    // the fail sweep (as when respond's fulfill CAS wins), so the callback is
    // still pending — the conditional insert is the only guard left.
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;
    let cb = pending_ask(&pool, &asker.id, &responder.id).await;

    db::force_terminate_agent(&pool, &asker.id).await.unwrap();

    let (tx, _rx) = broadcast::channel(64);
    tool_ctx!(ctx, &pool, &responder.id, &tx);
    let result = execute_tool(
        &ctx,
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "answer" }),
    )
    .await;

    let ToolResult::Error(msg) = result else {
        panic!("undeliverable response must surface as a tool error");
    };
    assert!(
        msg.contains("not delivered"),
        "error must say the response was recorded but not delivered: {msg}"
    );

    let cb_after = db::get_callback(&pool, &cb.id).await.unwrap().unwrap();
    assert_eq!(
        cb_after.status,
        db::CallbackStatus::Fulfilled,
        "the response payload stays recorded on the fulfilled callback"
    );
    let inbox = db::get_agent_inbox(&pool, &asker.id, true).await.unwrap();
    assert!(
        !inbox
            .iter()
            .any(|m| m.msg_type == db::MessageType::CallbackResponse),
        "no CallbackResponse may reach the terminated asker's inbox"
    );
}
