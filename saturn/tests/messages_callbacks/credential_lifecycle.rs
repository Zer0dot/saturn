//! FK-based credential lifecycle: delete-time reap
//! (`reap_unreferenced_credentials_for_integration`), the refcount check
//! (`db::credential_is_referenced`, counts watcher refs + MCP name-ownership),
//! and id-based resolvers. Drives the DB primitives the delete tools wrap.

use crate::common::{create_test_agent, test_pool};
use crate::support::integration;
use saturn::db::{self, Integration};
use saturn::tools::create_watcher::resolve_reuse_source;
use saturn::tools::integration_auth::reap_unreferenced_credentials_for_integration;
use serde_json::{json, Value};
use sqlx::SqlitePool;

struct Fixture {
    pool: SqlitePool,
    user: String,
    agent: String,
}

impl Fixture {
    async fn new() -> Self {
        let pool = test_pool().await;
        let user = db::create_or_get_user_by_name(&pool, "alice-user")
            .await
            .unwrap()
            .id;
        let agent = create_test_agent(&pool, "alice", None).await.id;
        Self { pool, user, agent }
    }

    async fn credential(&self, name: &str) -> String {
        db::create_credential(&self.pool, &self.user, name, b"ciphertext".to_vec())
            .await
            .unwrap()
            .id
    }

    async fn integration(&self, kind: &str, title: &str, config: Value) -> Integration {
        integration(&self.pool, kind, title, &config, &self.agent).await
    }

    /// Watcher whose `config.credential_refs` is `refs`.
    async fn watcher(&self, title: &str, refs: Value) -> Integration {
        let config = json!({
            "poll_command": "true",
            "interval_seconds": 60,
            "on_fire_message": "fired",
            "timeout_seconds": 60,
            "enabled": true,
            "credential_refs": refs,
        });
        self.integration("watcher", title, config).await
    }

    /// Watcher with one `TOKEN` ref to credential `id` named `name`.
    async fn token_watcher(&self, title: &str, id: &str, name: &str) -> Integration {
        let refs = json!([{
            "name": "TOKEN",
            "source_credential_id": id,
            "source_credential_name": name,
        }]);
        self.watcher(title, refs).await
    }

    /// HTTP tool linked by `credential_lookup_name` when `lookup` is set.
    async fn http(&self, title: &str, tool_name: &str, lookup: Option<&str>) -> Integration {
        let mut config = json!({
            "url": "https://example.test/{{$credential}}",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "bearer",
            "credential_status": "set",
            "tool_name": tool_name,
            "tool_description": "t",
        });
        if let Some(lookup) = lookup {
            config["auth_kind"] = json!("url_inline");
            config["credential_lookup_name"] = json!(lookup);
        }
        self.integration("http", title, config).await
    }

    async fn mcp(&self, title: &str) -> Integration {
        let config = json!({ "command": "echo", "args": [], "env_var_names": [] });
        self.integration("mcp", title, config).await
    }

    /// Deletes `integration` and reaps after it, as the delete tools do.
    async fn delete_and_reap(&self, integration: &Integration) -> usize {
        db::delete_integration(&self.pool, &integration.id)
            .await
            .unwrap();
        reap_unreferenced_credentials_for_integration(&self.pool, integration).await
    }

    async fn credential_exists(&self, id: &str) -> bool {
        db::get_credential(&self.pool, id).await.unwrap().is_some()
    }

    async fn reuse(
        &self,
        source: &Integration,
        env_var: Option<&str>,
    ) -> Result<(Option<String>, String), String> {
        resolve_reuse_source(&self.pool, 0, source, env_var).await
    }
}

#[tokio::test]
async fn reap_deletes_watcher_owned_credential_when_unreferenced() {
    let f = Fixture::new().await;
    let cred = f.credential("watcher:w1:TOKEN").await;
    let watcher = f
        .token_watcher("telegram-watcher", &cred, "watcher:w1:TOKEN")
        .await;

    assert_eq!(f.delete_and_reap(&watcher).await, 1);
    assert!(
        !f.credential_exists(&cred).await,
        "credential must be gone — this is the orphan leak the reap closes"
    );
}

#[tokio::test]
async fn reap_keeps_credential_still_referenced_by_http_companion() {
    let f = Fixture::new().await;
    let lookup = "watcher:w1:TOKEN";
    let cred = f.credential(lookup).await;
    let watcher = f.token_watcher("telegram-watcher", &cred, lookup).await;
    f.http("telegram-tool", "tg_send", Some(lookup)).await;

    assert_eq!(f.delete_and_reap(&watcher).await, 0);
    assert!(
        f.credential_exists(&cred).await,
        "shared credential must survive while the http half references it by lookup_name"
    );
}

#[tokio::test]
async fn reap_keeps_mcp_credential_reused_by_watcher() {
    let f = Fixture::new().await;
    let mcp = f.mcp("slack-mcp").await;
    let name = format!("mcp:{}:SLACK_BOT_TOKEN", mcp.id);
    let cred = f.credential(&name).await;
    let refs = json!([{
        "name": "SLACK_BOT_TOKEN",
        "source_credential_id": cred,
        "source_credential_name": name,
    }]);
    let watcher = f.watcher("slack-watcher", refs).await;

    assert_eq!(f.delete_and_reap(&watcher).await, 0);
    assert!(
        f.credential_exists(&cred).await,
        "MCP credential must survive while its owning MCP integration exists"
    );
}

/// Id refs and legacy name-only refs both count, or reap kills a live
/// credential; excluding the referencing integration is reap's own view.
#[tokio::test]
async fn credential_is_referenced_counts_watcher_refs_by_id_and_name() {
    let f = Fixture::new().await;
    let by_id = f.credential("BY_ID").await;
    let by_name = f.credential("watcher:w1:BY_NAME").await;
    let lonely = f.credential("LONELY").await;
    let refs = json!([
        { "name": "A", "source_credential_id": by_id, "source_credential_name": "unused" },
        { "name": "B", "source_credential_name": "watcher:w1:BY_NAME" },
    ]);
    let watcher = f.watcher("w", refs).await;

    for (cred, exclude, expected, why) in [
        (&by_id, None, true, "ref by source_credential_id"),
        (&by_name, None, true, "legacy ref by source_credential_name"),
        (&lonely, None, false, "unreferenced credential"),
        (
            &by_id,
            Some(watcher.id.as_str()),
            false,
            "excluding the sole referrer",
        ),
    ] {
        let referenced = db::credential_is_referenced(&f.pool, cred, exclude)
            .await
            .unwrap();
        assert_eq!(referenced, expected, "{why}");
    }
}

#[tokio::test]
async fn credential_resolvers_by_id_and_name_exclude_system_rows() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let cred = db::create_credential(&pool, &user.id, "RESOLVE_ME", b"secret-blob".to_vec())
        .await
        .unwrap();
    // BYOK keys are system-owned and must be invisible to both resolvers.
    let sys = db::create_credential(&pool, "system", "anthropic", b"sys".to_vec())
        .await
        .unwrap();

    for (id, name, expected) in [
        (&cred.id, "RESOLVE_ME", Some(&cred)),
        (&sys.id, "anthropic", None),
    ] {
        let blob = db::get_encrypted_credential_by_id(&pool, id).await.unwrap();
        assert_eq!(
            blob,
            expected.map(|_| b"secret-blob".to_vec()),
            "{name} by id"
        );
        let resolved = db::get_credential_id_by_name(&pool, name).await.unwrap();
        assert_eq!(resolved, expected.map(|c| c.id.clone()), "{name} by name");
    }
}

#[tokio::test]
async fn resolve_reuse_from_http_sources() {
    let f = Fixture::new().await;
    let fk_cred = f.credential("TG_TOKEN").await;
    let by_fk = f.http("telegram-tool", "tg_send", None).await;
    db::set_integration_credential(&f.pool, &by_fk.id, &fk_cred)
        .await
        .unwrap();
    let by_fk = db::get_integration(&f.pool, &by_fk.id)
        .await
        .unwrap()
        .unwrap();
    let lookup = "watcher:w1:TOKEN";
    let lookup_cred = f.credential(lookup).await;
    let by_lookup = f.http("lookup-tool", "tg_lookup", Some(lookup)).await;
    let bare = f.http("no-cred", "noop", None).await;

    let resolved = f.reuse(&by_fk, None).await.unwrap();
    assert_eq!(
        resolved,
        (Some(fk_cred), "TG_TOKEN".to_string()),
        "FK source"
    );
    let resolved = f.reuse(&by_lookup, None).await.unwrap();
    assert_eq!(
        resolved,
        (Some(lookup_cred), lookup.to_string()),
        "lookup_name falls back to the credential id"
    );
    assert!(
        f.reuse(&bare, None).await.is_err(),
        "an http source with no credential must error, not resolve to an empty token"
    );
}

#[tokio::test]
async fn resolve_reuse_from_watcher_and_mcp_sources() {
    let f = Fixture::new().await;
    let watcher_cred = f.credential("watcher:w1:TOKEN").await;
    let watcher = f
        .token_watcher("src-watcher", &watcher_cred, "watcher:w1:TOKEN")
        .await;
    let mcp = f.mcp("slack-mcp").await;
    let mcp_name = format!("mcp:{}:SLACK", mcp.id);
    let mcp_cred = f.credential(&mcp_name).await;

    let (id, _) = f.reuse(&watcher, Some("TOKEN")).await.unwrap();
    assert_eq!(
        id,
        Some(watcher_cred),
        "watcher reuse resolves the ref's id"
    );
    let resolved = f.reuse(&mcp, Some("SLACK")).await.unwrap();
    assert_eq!(
        resolved,
        (Some(mcp_cred), mcp_name),
        "mcp reuse resolves the name-owned credential"
    );
}

#[tokio::test]
async fn migration_004_backfill_links_fk_from_lookup_name_skipping_system() {
    let f = Fixture::new().await;
    let name = "watcher:w1:TOKEN";
    let cred = f.credential(name).await;
    let http = f.http("telegram-tool", "tg", Some(name)).await;
    // A system-owned credential whose name an integration must NOT pick up.
    db::create_credential(&f.pool, "system", "syscred", b"x".to_vec())
        .await
        .unwrap();
    let http_sys = f.http("sys-tool", "sys", Some("syscred")).await;

    let migration = include_str!("../../migrations/004_credential_fk_linkage.sql");
    sqlx::raw_sql(migration).execute(&f.pool).await.unwrap();

    let linked = db::get_integration(&f.pool, &http.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        linked.credential_id.as_deref(),
        Some(cred.as_str()),
        "FK must be backfilled from the matching lookup_name credential"
    );
    let unlinked = db::get_integration(&f.pool, &http_sys.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        unlinked.credential_id, None,
        "a system-owned credential name must NOT backfill the FK"
    );
}
