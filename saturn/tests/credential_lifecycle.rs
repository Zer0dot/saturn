//! Tests for FK-based credential lifecycle: the delete-time reap
//! (`integration_auth::reap_unreferenced_credentials_for_integration`), the
//! authoritative refcount (`db::credential_is_referenced` now also counts
//! watcher `credential_refs` and MCP name-ownership), and the id-based
//! resolvers (`get_encrypted_credential_by_id` / `get_credential_id_by_name`).
//!
//! Following the established convention (tools_http_integration_crud.rs): drive
//! the DB-level primitives directly rather than constructing a `ToolContext`.
//! The reap helper deliberately takes `(pool, &Integration)` so this is the
//! full behavioral surface — the delete tools are thin wrappers over it.

use saturn::db;
use saturn::tools::integration_auth::reap_unreferenced_credentials_for_integration;

mod common;

use common::{create_test_agent, test_pool};

async fn seed_credential(pool: &sqlx::SqlitePool, user_id: &str, name: &str) -> String {
    db::create_credential(pool, user_id, name, b"ciphertext".to_vec())
        .await
        .unwrap()
        .id
}

/// Seed a watcher integration whose `config.credential_refs` is `refs`.
async fn seed_watcher(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    title: &str,
    refs: serde_json::Value,
) -> String {
    let config = serde_json::json!({
        "poll_command": "true",
        "interval_seconds": 60,
        "on_fire_message": "fired",
        "timeout_seconds": 60,
        "enabled": true,
        "credential_refs": refs,
    });
    db::create_integration(
        pool,
        "watcher",
        "watcher",
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap()
    .id
}

/// Seed an HTTP integration referencing a credential by `credential_lookup_name`.
async fn seed_http_with_lookup(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    title: &str,
    tool_name: &str,
    lookup_name: &str,
) -> String {
    let config = serde_json::json!({
        "url": "https://example.test/{{$credential}}",
        "method": "POST",
        "headers": {},
        "body_schema": {},
        "auth_kind": "url_inline",
        "credential_status": "set",
        "tool_name": tool_name,
        "tool_description": "t",
        "credential_lookup_name": lookup_name,
    });
    db::create_integration(
        pool,
        "http",
        "http",
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap()
    .id
}

async fn seed_mcp(pool: &sqlx::SqlitePool, creator_agent_id: &str, title: &str) -> String {
    let config = serde_json::json!({ "command": "echo", "args": [], "env_var_names": [] });
    db::create_integration(
        pool,
        "mcp",
        "mcp",
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn reap_deletes_watcher_owned_credential_when_unreferenced() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;

    let cred_id = seed_credential(&pool, &user.id, "watcher:w1:TOKEN").await;
    let wid = seed_watcher(
        &pool,
        &agent.id,
        "telegram-watcher",
        serde_json::json!([{
            "name": "TOKEN",
            "source_credential_id": cred_id,
            "source_credential_name": "watcher:w1:TOKEN",
        }]),
    )
    .await;

    // Mirror the real callers: capture the row, delete it, then reap.
    let integration = db::get_integration(&pool, &wid).await.unwrap().unwrap();
    db::delete_integration(&pool, &wid).await.unwrap();
    let reaped = reap_unreferenced_credentials_for_integration(&pool, &integration).await;

    assert_eq!(reaped, 1, "the watcher's own credential should be reaped");
    assert!(
        db::get_credential(&pool, &cred_id).await.unwrap().is_none(),
        "credential must be gone — this is the orphan leak the reap closes"
    );
}

#[tokio::test]
async fn reap_keeps_credential_still_referenced_by_http_companion() {
    // Telegram pair: deleting the watcher must NOT delete the shared
    // credential while the http companion still references it by name.
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;

    let lookup = "watcher:w1:TOKEN";
    let cred_id = seed_credential(&pool, &user.id, lookup).await;
    let wid = seed_watcher(
        &pool,
        &agent.id,
        "telegram-watcher",
        serde_json::json!([{
            "name": "TOKEN",
            "source_credential_id": cred_id,
            "source_credential_name": lookup,
        }]),
    )
    .await;
    let _http = seed_http_with_lookup(&pool, &agent.id, "telegram-tool", "tg_send", lookup).await;

    let integration = db::get_integration(&pool, &wid).await.unwrap().unwrap();
    db::delete_integration(&pool, &wid).await.unwrap();
    let reaped = reap_unreferenced_credentials_for_integration(&pool, &integration).await;

    assert_eq!(
        reaped, 0,
        "credential is still referenced by the http companion"
    );
    assert!(
        db::get_credential(&pool, &cred_id).await.unwrap().is_some(),
        "shared credential must survive while the http half references it by lookup_name"
    );
}

#[tokio::test]
async fn reap_keeps_mcp_credential_reused_by_watcher() {
    // A watcher reusing an MCP integration's credential must not delete it on
    // teardown — the MCP integration still owns it by name convention.
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;

    let mcp_id = seed_mcp(&pool, &agent.id, "slack-mcp").await;
    let cred_name = format!("mcp:{}:SLACK_BOT_TOKEN", mcp_id);
    let cred_id = seed_credential(&pool, &user.id, &cred_name).await;
    let wid = seed_watcher(
        &pool,
        &agent.id,
        "slack-watcher",
        serde_json::json!([{
            "name": "SLACK_BOT_TOKEN",
            "source_credential_id": cred_id,
            "source_credential_name": cred_name,
        }]),
    )
    .await;

    let integration = db::get_integration(&pool, &wid).await.unwrap().unwrap();
    db::delete_integration(&pool, &wid).await.unwrap();
    let reaped = reap_unreferenced_credentials_for_integration(&pool, &integration).await;

    assert_eq!(
        reaped, 0,
        "MCP-owned credential must not be reaped by a reuser"
    );
    assert!(
        db::get_credential(&pool, &cred_id).await.unwrap().is_some(),
        "MCP credential must survive while its owning MCP integration exists"
    );
}

#[tokio::test]
async fn credential_is_referenced_counts_watcher_refs_by_id_and_name() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;

    let cred_by_id = seed_credential(&pool, &user.id, "BY_ID").await;
    let cred_by_name = seed_credential(&pool, &user.id, "watcher:w1:BY_NAME").await;
    let cred_lonely = seed_credential(&pool, &user.id, "LONELY").await;

    // One ref carries the id; the other only the legacy name (no id) — both
    // styles must be counted, otherwise reap would delete a live credential.
    let wid = seed_watcher(
        &pool,
        &agent.id,
        "w",
        serde_json::json!([
            { "name": "A", "source_credential_id": cred_by_id, "source_credential_name": "unused" },
            { "name": "B", "source_credential_name": "watcher:w1:BY_NAME" },
        ]),
    )
    .await;

    assert!(
        db::credential_is_referenced(&pool, &cred_by_id, None)
            .await
            .unwrap(),
        "ref by source_credential_id must count"
    );
    assert!(
        db::credential_is_referenced(&pool, &cred_by_name, None)
            .await
            .unwrap(),
        "legacy ref by source_credential_name must count"
    );
    assert!(
        !db::credential_is_referenced(&pool, &cred_lonely, None)
            .await
            .unwrap(),
        "an unreferenced credential must report as unreferenced"
    );
    // Excluding the only referencing integration drops both to unreferenced
    // (this is exactly how reap sees its own just-deleted watcher).
    assert!(
        !db::credential_is_referenced(&pool, &cred_by_id, Some(&wid))
            .await
            .unwrap(),
        "excluding the referencing watcher must make the credential reapable"
    );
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

    assert_eq!(
        db::get_encrypted_credential_by_id(&pool, &cred.id)
            .await
            .unwrap(),
        Some(b"secret-blob".to_vec()),
        "by-id resolver returns the stored ciphertext"
    );
    assert_eq!(
        db::get_credential_id_by_name(&pool, "RESOLVE_ME")
            .await
            .unwrap(),
        Some(cred.id.clone()),
        "name→id resolver returns the credential id"
    );

    // A system-scoped row (BYOK provider key) must be invisible to both, so an
    // integration credential can never accidentally pick up a provider key.
    let sys = db::create_credential(&pool, "system", "anthropic", b"sys".to_vec())
        .await
        .unwrap();
    assert!(
        db::get_encrypted_credential_by_id(&pool, &sys.id)
            .await
            .unwrap()
            .is_none(),
        "by-id resolver must exclude system-owned rows"
    );
    assert!(
        db::get_credential_id_by_name(&pool, "anthropic")
            .await
            .unwrap()
            .is_none(),
        "name→id resolver must exclude system-owned rows"
    );
}

// ---- Phase 2: cross-kind credential reuse (kills the drift) ----

/// HTTP integration with no credential link in config (FK set separately).
async fn seed_http_bare(
    pool: &sqlx::SqlitePool,
    creator_agent_id: &str,
    title: &str,
    tool_name: &str,
) -> String {
    let config = serde_json::json!({
        "url": "https://example.test/{{$credential}}",
        "method": "POST",
        "headers": {},
        "body_schema": {},
        "auth_kind": "bearer",
        "credential_status": "set",
        "tool_name": tool_name,
        "tool_description": "t",
    });
    db::create_integration(
        pool,
        "http",
        "http",
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        creator_agent_id,
    )
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn resolve_reuse_from_http_fk_source() {
    // The case bob's agent needed: re-bind a new watcher to the http
    // companion's credential. Previously hard-rejected as "MCP only".
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let cred_id = seed_credential(&pool, &user.id, "TG_TOKEN").await;
    let http = seed_http_bare(&pool, &agent.id, "telegram-tool", "tg_send").await;
    db::set_integration_credential(&pool, &http, &cred_id)
        .await
        .unwrap();

    let integ = db::get_integration(&pool, &http).await.unwrap().unwrap();
    let (id, name) = saturn::tools::create_watcher::resolve_reuse_source(&pool, 0, &integ, None)
        .await
        .unwrap();
    assert_eq!(
        id,
        Some(cred_id),
        "http reuse resolves the FK credential id"
    );
    assert_eq!(name, "TG_TOKEN");
}

#[tokio::test]
async fn resolve_reuse_from_http_lookup_name_source() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let lookup = "watcher:w1:TOKEN";
    let cred_id = seed_credential(&pool, &user.id, lookup).await;
    let http = seed_http_with_lookup(&pool, &agent.id, "telegram-tool", "tg_send", lookup).await;

    let integ = db::get_integration(&pool, &http).await.unwrap().unwrap();
    let (id, name) = saturn::tools::create_watcher::resolve_reuse_source(&pool, 0, &integ, None)
        .await
        .unwrap();
    assert_eq!(
        id,
        Some(cred_id),
        "http reuse falls back to lookup_name → id"
    );
    assert_eq!(name, lookup);
}

#[tokio::test]
async fn resolve_reuse_from_watcher_source_by_env_var() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let cred_id = seed_credential(&pool, &user.id, "watcher:w1:TOKEN").await;
    let wid = seed_watcher(
        &pool,
        &agent.id,
        "src-watcher",
        serde_json::json!([{
            "name": "TOKEN",
            "source_credential_id": cred_id,
            "source_credential_name": "watcher:w1:TOKEN",
        }]),
    )
    .await;

    let integ = db::get_integration(&pool, &wid).await.unwrap().unwrap();
    let (id, _name) =
        saturn::tools::create_watcher::resolve_reuse_source(&pool, 0, &integ, Some("TOKEN"))
            .await
            .unwrap();
    assert_eq!(
        id,
        Some(cred_id),
        "watcher reuse resolves the ref's credential id"
    );
}

#[tokio::test]
async fn resolve_reuse_from_mcp_source() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;
    let mcp = seed_mcp(&pool, &agent.id, "slack-mcp").await;
    let cred_name = format!("mcp:{}:SLACK", mcp);
    let cred_id = seed_credential(&pool, &user.id, &cred_name).await;

    let integ = db::get_integration(&pool, &mcp).await.unwrap().unwrap();
    let (id, name) =
        saturn::tools::create_watcher::resolve_reuse_source(&pool, 0, &integ, Some("SLACK"))
            .await
            .unwrap();
    assert_eq!(id, Some(cred_id));
    assert_eq!(name, cred_name);
}

#[tokio::test]
async fn resolve_reuse_rejects_http_without_credential() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "alice", None).await;
    let http = seed_http_bare(&pool, &agent.id, "no-cred", "noop").await;
    let integ = db::get_integration(&pool, &http).await.unwrap().unwrap();
    assert!(
        saturn::tools::create_watcher::resolve_reuse_source(&pool, 0, &integ, None)
            .await
            .is_err(),
        "an http source with no credential must error, not resolve to an empty token"
    );
}

// ---- migration 004 backfill (the load-bearing UPDATE) ----

#[tokio::test]
async fn migration_004_backfill_links_fk_from_lookup_name_skipping_system() {
    // `test_pool` runs migration 004 on an empty DB (no-op), so exercise the
    // load-bearing backfill UPDATE directly against pre-migration-shape rows:
    // an http integration with `credential_lookup_name` set + FK NULL.
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let agent = create_test_agent(&pool, "alice", None).await;

    let cname = "watcher:w1:TOKEN";
    let cred_id = seed_credential(&pool, &user.id, cname).await;
    let http = seed_http_with_lookup(&pool, &agent.id, "telegram-tool", "tg", cname).await;

    // A system-owned credential whose name an integration must NOT pick up.
    db::create_credential(&pool, "system", "syscred", b"x".to_vec())
        .await
        .unwrap();
    let http_sys = seed_http_with_lookup(&pool, &agent.id, "sys-tool", "sys", "syscred").await;

    // The exact backfill statement from migrations/004_credential_fk_linkage.sql.
    sqlx::query(
        "UPDATE integrations \
         SET credential_id = ( \
             SELECT c.id FROM credentials c \
             WHERE c.name = json_extract(integrations.config, '$.credential_lookup_name') \
               AND c.owner_user_id != 'system') \
         WHERE kind = 'http' AND credential_id IS NULL \
           AND json_extract(config, '$.credential_lookup_name') IS NOT NULL \
           AND EXISTS ( \
             SELECT 1 FROM credentials c \
             WHERE c.name = json_extract(integrations.config, '$.credential_lookup_name') \
               AND c.owner_user_id != 'system')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let int = db::get_integration(&pool, &http).await.unwrap().unwrap();
    assert_eq!(
        int.credential_id.as_deref(),
        Some(cred_id.as_str()),
        "FK must be backfilled from the matching lookup_name credential"
    );
    let int_sys = db::get_integration(&pool, &http_sys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        int_sys.credential_id, None,
        "a system-owned credential name must NOT backfill the FK"
    );
}
