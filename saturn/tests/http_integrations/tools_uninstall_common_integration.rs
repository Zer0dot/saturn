//! Tests for `uninstall_common_integration`: registration + the DB-level
//! teardown (atomic multi-delete + credential reap) exec performs, exercised
//! directly since exec needs a full ToolContext unavailable in tests.

use saturn::db;
use saturn::tools::integration_auth::reap_unreferenced_credentials_for_integration;
use serde_json::json;

use crate::common::{create_test_agent, test_pool};

async fn seed_cred(pool: &sqlx::SqlitePool, user: &str, name: &str) -> String {
    db::create_credential(pool, user, name, b"ct".to_vec())
        .await
        .unwrap()
        .id
}

async fn seed_integration(
    pool: &sqlx::SqlitePool,
    agent: &str,
    kind: &str,
    title: &str,
    config: serde_json::Value,
) -> String {
    let id = db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        agent,
    )
    .await
    .unwrap()
    .id;
    db::create_agent_integration(pool, agent, &id)
        .await
        .unwrap();
    id
}

#[test]
fn uninstall_tool_registered_and_ephemeral_disabled() {
    assert!(
        saturn::tools::builtin_tool_names().contains(&"uninstall_common_integration"),
        "must appear in builtin_tool_names()"
    );
    assert!(
        saturn::tools::get_tool_definitions()
            .iter()
            .any(|t| t.name.as_str() == "uninstall_common_integration"),
        "must appear in get_tool_definitions()"
    );
    assert!(
        saturn::tools::is_ephemeral_disabled("uninstall_common_integration"),
        "uninstall mutates state — ephemeral forks must not call it"
    );
}

#[tokio::test]
async fn delete_integrations_atomic_removes_rows_and_links() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alice", None).await;
    let w = seed_integration(
        &pool,
        &agent.id,
        "watcher",
        "telegram-watcher",
        json!({"credential_refs": []}),
    )
    .await;
    let h = seed_integration(
        &pool,
        &agent.id,
        "http",
        "telegram-tool",
        json!({"tool_name": "tg"}),
    )
    .await;

    let deleted = db::delete_integrations_atomic(&pool, &[w.clone(), h.clone()])
        .await
        .unwrap();
    assert_eq!(deleted, 2);
    assert!(db::get_integration(&pool, &w).await.unwrap().is_none());
    assert!(db::get_integration(&pool, &h).await.unwrap().is_none());
    assert!(
        db::get_integrations_for_agent(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty(),
        "agent_integrations links must be cascade-deleted with the rows"
    );
}

#[tokio::test]
async fn uninstall_teardown_reaps_shared_credential() {
    // Telegram shape: watcher + http share one credential. Tearing down both
    // (what uninstall does) must reap the shared credential — no orphan.
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice-user")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let cname = "watcher:w1:TELEGRAM_BOT_TOKEN";
    let cred = seed_cred(&pool, &user.id, cname).await;
    let w = seed_integration(
        &pool, &agent.id, "watcher", "telegram-watcher",
        json!({"credential_refs": [{"name": "TELEGRAM_BOT_TOKEN", "source_credential_id": cred, "source_credential_name": cname}]}),
    )
    .await;
    let h = seed_integration(
        &pool,
        &agent.id,
        "http",
        "telegram-tool",
        json!({"tool_name": "tg_send", "credential_lookup_name": cname}),
    )
    .await;

    // Capture rows (as exec does), tear down atomically, reap each half.
    let wi = db::get_integration(&pool, &w).await.unwrap().unwrap();
    let hi = db::get_integration(&pool, &h).await.unwrap().unwrap();
    db::delete_integrations_atomic(&pool, &[w, h])
        .await
        .unwrap();
    reap_unreferenced_credentials_for_integration(&pool, &wi).await;
    reap_unreferenced_credentials_for_integration(&pool, &hi).await;

    assert!(
        db::get_credential(&pool, &cred).await.unwrap().is_none(),
        "shared credential must be reaped once both halves are gone"
    );
}

#[tokio::test]
async fn uninstall_teardown_keeps_credential_referenced_elsewhere() {
    // A third integration still references the credential → teardown of the
    // pair must NOT delete it.
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice-user")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let cname = "watcher:w1:TELEGRAM_BOT_TOKEN";
    let cred = seed_cred(&pool, &user.id, cname).await;
    let w = seed_integration(
        &pool, &agent.id, "watcher", "telegram-watcher",
        json!({"credential_refs": [{"name": "T", "source_credential_id": cred, "source_credential_name": cname}]}),
    )
    .await;
    let h = seed_integration(
        &pool,
        &agent.id,
        "http",
        "telegram-tool",
        json!({"tool_name": "tg", "credential_lookup_name": cname}),
    )
    .await;
    let _other = seed_integration(
        &pool,
        &agent.id,
        "http",
        "other-tool",
        json!({"tool_name": "other", "credential_lookup_name": cname}),
    )
    .await;

    let wi = db::get_integration(&pool, &w).await.unwrap().unwrap();
    let hi = db::get_integration(&pool, &h).await.unwrap().unwrap();
    db::delete_integrations_atomic(&pool, &[w, h])
        .await
        .unwrap();
    reap_unreferenced_credentials_for_integration(&pool, &wi).await;
    reap_unreferenced_credentials_for_integration(&pool, &hi).await;

    assert!(
        db::get_credential(&pool, &cred).await.unwrap().is_some(),
        "credential still referenced by a third integration must survive teardown"
    );
}

/// Regression: uninstall must drop queued watcher fires, like other deletes.
#[tokio::test]
async fn uninstall_purges_pending_trigger_messages() {
    use saturn::tools::{execute_tool, ToolContext, ToolResult};

    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alice", None).await;
    let watcher = seed_integration(
        &pool,
        &agent.id,
        "watcher",
        "tg-watcher",
        json!({"credential_refs": [], "catalog_origin":{"slug":"telegram"}}),
    )
    .await;
    let queued = crate::common::create_test_message(
        &pool,
        &agent.id,
        &format!("[trigger:watcher:{watcher}] fired"),
    )
    .await;

    let config = saturn::config::Config::default();
    let ctx = ToolContext {
        pool: &pool,
        agent_id: &agent.id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tokio::sync::broadcast::channel(32).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: ".",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &saturn::credentials::CredentialKey::from_secret("synthetic-test-key"),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &std::collections::HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &Default::default(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    let result = execute_tool(
        &ctx,
        "uninstall_common_integration",
        &json!({"name_prefix": "tg"}),
    )
    .await;

    assert!(matches!(result, ToolResult::Success(_)));
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_none());
}

#[tokio::test]
async fn legacy_telegram_reserves_its_prefix_and_keeps_custom_poller_paired() {
    use crate::common::exec_tool;
    use saturn::tools::ToolResult;
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "legacy", None).await;
    let watcher = seed_integration(
        &pool,
        &agent.id,
        "watcher",
        "tg-watcher",
        json!({"poll_command":"custom"}),
    )
    .await;
    let sender=seed_integration(&pool,&agent.id,"http","tg-tool",json!({"url":"https://api.telegram.org/bot{{$credential}}/sendMessage","credential_lookup_name":format!("watcher:{watcher}:TELEGRAM_BOT_TOKEN")})).await;
    assert!(matches!(
        exec_tool(
            &pool,
            &agent.id,
            "install_common_integration",
            json!({"slug":"gmail","name_prefix":"tg"})
        )
        .await,
        ToolResult::Error(_)
    ));
    assert!(matches!(
        exec_tool(
            &pool,
            &agent.id,
            "uninstall_common_integration",
            json!({"name_prefix":"tg"})
        )
        .await,
        ToolResult::Success(_)
    ));
    for id in [sender, watcher] {
        assert!(db::get_integration(&pool, &id).await.unwrap().is_none());
    }
}
