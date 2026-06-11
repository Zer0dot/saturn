//! Tests for `uninstall_common_integration` — registration + the DB-level
//! teardown it performs (atomic multi-delete + credential reap). The exec
//! orchestration needs a full ToolContext (per the established convention,
//! not constructed in tests); these lock the composed effect via the same
//! primitives exec calls.

use saturn::db;
use saturn::tools::integration_auth::reap_unreferenced_credentials_for_integration;
use serde_json::json;

mod common;

use common::{create_test_agent, test_pool};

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
    let user = db::create_or_get_user_by_name(&pool, "alice")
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

    // Capture rows (as exec does), tear down atomically, reap each captured half.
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
    let user = db::create_or_get_user_by_name(&pool, "alice")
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
