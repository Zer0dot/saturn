//! Regression: `send_message`'s callback-fulfill claims the callback (CAS)
//! before persisting the response payload. If that write faults after a
//! winning claim, the row must revert to `pending` (via `reopen_callback`) so
//! the answer is retryable, not lost behind the CAS reject — mirrors the REST
//! `handle_callback_response` guard. Test forces the post-claim write to fail
//! via a trigger aborting UPDATEs of `response_payload` only.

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

/// Read a callback's raw status without selecting `response_payload` — keeps
/// the assertion independent of the payload-write machinery under test.
async fn callback_status(pool: &sqlx::SqlitePool, id: &str) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM callbacks WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("callback row exists")
}

#[tokio::test]
async fn agent_fulfill_reopens_callback_when_payload_write_faults() {
    let pool = test_pool().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let responder = create_test_agent(&pool, "responder", None).await;

    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("pick one"),
            options: Some(&["a".to_string(), "b".to_string()]),
            ..db::NewCallback::new(
                &MessageSender::Agent(asker.id.clone()),
                Some(&responder.id),
                60,
            )
        },
    )
    .await
    .unwrap();

    // Aborts response_payload UPDATEs; fulfill/reopen's status-only UPDATEs pass through.
    sqlx::query(
        "CREATE TRIGGER block_payload_write BEFORE UPDATE OF response_payload ON callbacks \
         BEGIN SELECT RAISE(ABORT, 'blocked'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    let config = Config::default();
    let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watcher_runtime = WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();
    let (tx, _rx) = broadcast::channel(64);

    let ctx = ToolContext {
        pool: &pool,
        agent_id: &responder.id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tx,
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

    let result = execute_tool(
        &ctx,
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "a" }),
    )
    .await;

    assert!(
        matches!(result, ToolResult::Error(_)),
        "a faulting payload write must surface as a tool error"
    );
    assert_eq!(
        callback_status(&pool, &cb.id).await,
        "pending",
        "the claim must be reverted to pending so the lost response is retryable"
    );

    // The retry is clean: drop the fault and re-fulfill through the same path.
    sqlx::query("DROP TRIGGER block_payload_write")
        .execute(&pool)
        .await
        .unwrap();
    let retry = execute_tool(
        &ctx,
        "send_message",
        &json!({ "callback_id": cb.id, "payload": "a" }),
    )
    .await;
    assert!(
        matches!(retry, ToolResult::Success(_)),
        "the reopened callback must be fulfillable on retry"
    );
    assert_eq!(callback_status(&pool, &cb.id).await, "fulfilled");
}
