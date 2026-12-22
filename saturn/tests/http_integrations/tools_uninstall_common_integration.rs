//! `uninstall_common_integration`: the atomic multi-delete and credential reap
//! it performs, queued-fire purge, and legacy Telegram prefix pairing.

use saturn::db;
use saturn::tools::integration_auth::reap_unreferenced_credentials_for_integration;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::support::{credential, user};
use crate::common::{create_test_agent, create_test_message, exec_tool, test_pool, ToolResultExt};

/// `kind` row created by and attached to `agent`.
async fn seed(pool: &SqlitePool, agent: &str, kind: &str, title: &str, config: Value) -> String {
    let config = config.to_string();
    let new = db::NewAttachedIntegration::by_agent(kind, title, &config, agent);
    db::create_attached_integration(pool, &new)
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn delete_integrations_atomic_removes_rows_and_links() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alice", None).await;
    let refs = json!({"credential_refs": []});
    let w = seed(&pool, &agent.id, "watcher", "telegram-watcher", refs).await;
    let h = seed(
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

/// Telegram shape: a watcher + http pair share one credential. Tearing both
/// down reaps it unless a third integration still names it.
#[tokio::test]
async fn uninstall_teardown_reaps_shared_credential_unless_referenced_elsewhere() {
    for (label, third_ref) in [("pair only", false), ("third referrer", true)] {
        let pool = test_pool().await;
        let user_id = user(&pool, "alice-user").await;
        let agent = create_test_agent(&pool, "alice", None).await;
        let cname = "watcher:w1:TELEGRAM_BOT_TOKEN";
        let cred = credential(&pool, &user_id, cname, "x").await;
        let refs = json!({"credential_refs": [{
            "name": "TELEGRAM_BOT_TOKEN",
            "source_credential_id": cred,
            "source_credential_name": cname,
        }]});
        let w = seed(&pool, &agent.id, "watcher", "telegram-watcher", refs).await;
        let tool = json!({"tool_name": "tg_send", "credential_lookup_name": cname});
        let h = seed(&pool, &agent.id, "http", "telegram-tool", tool).await;
        if third_ref {
            let other = json!({"tool_name": "other", "credential_lookup_name": cname});
            seed(&pool, &agent.id, "http", "other-tool", other).await;
        }

        let wi = db::get_integration(&pool, &w).await.unwrap().unwrap();
        let hi = db::get_integration(&pool, &h).await.unwrap().unwrap();
        db::delete_integrations_atomic(&pool, &[w, h])
            .await
            .unwrap();
        reap_unreferenced_credentials_for_integration(&pool, &wi).await;
        reap_unreferenced_credentials_for_integration(&pool, &hi).await;

        let survives = db::get_credential(&pool, &cred).await.unwrap().is_some();
        assert_eq!(survives, third_ref, "{label}");
    }
}

/// Uninstall must drop queued watcher fires, like other deletes.
#[tokio::test]
async fn uninstall_purges_pending_trigger_messages() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alice", None).await;
    let config = json!({"credential_refs": [], "catalog_origin": {"slug": "telegram"}});
    let watcher = seed(&pool, &agent.id, "watcher", "tg-watcher", config).await;
    let fire = format!("[trigger:watcher:{watcher}] fired");
    let queued = create_test_message(&pool, &agent.id, &fire).await;

    let args = json!({"name_prefix": "tg"});
    exec_tool(&pool, &agent.id, "uninstall_common_integration", args)
        .await
        .ok();
    assert!(db::get_message(&pool, &queued.id).await.unwrap().is_none());
}

#[tokio::test]
async fn legacy_telegram_reserves_its_prefix_and_keeps_custom_poller_paired() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "legacy", None).await;
    let poller = json!({"poll_command": "custom"});
    let watcher = seed(&pool, &agent.id, "watcher", "tg-watcher", poller).await;
    let config = json!({
        "url": "https://api.telegram.org/bot{{$credential}}/sendMessage",
        "credential_lookup_name": format!("watcher:{watcher}:TELEGRAM_BOT_TOKEN"),
    });
    let sender = seed(&pool, &agent.id, "http", "tg-tool", config).await;

    let install = json!({"slug": "gmail", "name_prefix": "tg"});
    exec_tool(&pool, &agent.id, "install_common_integration", install)
        .await
        .err();
    let uninstall = json!({"name_prefix": "tg"});
    exec_tool(&pool, &agent.id, "uninstall_common_integration", uninstall)
        .await
        .ok();
    for id in [sender, watcher] {
        assert!(db::get_integration(&pool, &id).await.unwrap().is_none());
    }
}
