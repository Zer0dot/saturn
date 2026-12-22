use super::*;
use crate::config::DatabaseConfig;
use sqlx::sqlite::SqlitePoolOptions;

mod export;
mod positions;
mod publication;
mod round_trip;
mod staging;

/// Every table `scrub_canvas_permissions` deletes; the fixture seeds each.
const AUTHORITY_TABLES: [&str; 8] = [
    "authorization_callbacks",
    "authorization_links",
    "authorization_turns",
    "authorization_inputs",
    "authorization_history",
    "authorization_conversation",
    "authorization_global",
    "agent_host_grant",
];

async fn authority_rows(pool: &SqlitePool, table: &str) -> i64 {
    count(pool, &format!("SELECT COUNT(*) FROM {table}")).await
}

async fn assert_no_communication_authority(pool: &SqlitePool) {
    for table in AUTHORITY_TABLES {
        assert_eq!(authority_rows(pool, table).await, 0, "{table}");
    }
    assert_counts(
        pool,
        &[
            ("SELECT COUNT(*) FROM settings WHERE key GLOB 'approval_communication_destination:*'", 0),
            ("SELECT consumed FROM communication_reply_events WHERE message_id='receipt'", 1),
        ],
    )
    .await;
}

fn db_config(path: &str) -> DatabaseConfig {
    DatabaseConfig {
        path: path.to_string(),
        ..Default::default()
    }
}

async fn open_readonly(path: &Path) -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(path).read_only(true))
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn assert_counts(pool: &SqlitePool, rows: &[(&str, i64)]) {
    for (sql, expected) in rows {
        assert_eq!(count(pool, sql).await, *expected, "{sql}");
    }
}

async fn assert_integrity(path: &Path) {
    let pool = open_readonly(path).await;
    let row: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, "ok");
    pool.close().await;
}

/// An unscrubbed runtime-only bundle of `pool`, as an older build packed it,
/// plus the snapshot file it packed.
async fn raw_bundle(pool: SqlitePool, dir: &Path) -> (Vec<u8>, PathBuf) {
    let snapshot = dir.join("snapshot.db");
    vacuum_into(&pool, &snapshot).await.unwrap();
    pool.close().await;
    let bytes = pack_tar_gz(&[(&snapshot, RUNTIME_DB_MEMBER)]).unwrap();
    (bytes, snapshot)
}

/// Stages and applies `bytes` onto a fresh canvas path, then opens it.
async fn restore(bytes: Vec<u8>) -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::TempDir::new().unwrap();
    let dest = dir.path().join("saturn.db");
    let dest = dest.to_str().unwrap();
    stage_import(bytes, dest, None, 64 << 20).await.unwrap();
    assert!(apply_staged(dest).unwrap());
    let pool = crate::create_pool(&db_config(dest)).await.unwrap();
    (dir, pool)
}

async fn seed_runtime_db(path: &str) -> SqlitePool {
    let pool = crate::create_pool(&db_config(path)).await.unwrap();
    crate::run_migrations(&pool).await.unwrap();
    crate::db::ensure_system_user(&pool).await.unwrap();
    crate::db::save_github_installation(
        &pool,
        42,
        "octocat",
        Some("User"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some("selected"),
        None,
    )
    .await
    .unwrap();
    // GitHub App reg carries an opaque encrypted key; must be scrubbed on export.
    crate::db::save_github_app(
        &pool,
        4082501,
        "saturn-app",
        None,
        b"enc-private-key-blob",
        None,
        None,
        Some("manifest"),
        Some("octocat"),
        None,
    )
    .await
    .unwrap();
    // Encrypted PAT must likewise never leave the instance in a backup.
    crate::db::save_github_pat(&pool, b"enc-pat-blob", "octocat", Some(7), None)
        .await
        .unwrap();
    // Codex OAuth pair (managed provider row + refresh token) and one
    // user-registered provider, which must survive the scrub.
    let key = crate::credentials::CredentialKey::from_secret(&"k".repeat(32));
    crate::db::save_managed_provider_login(
        &pool,
        &key,
        "codex",
        "Codex",
        "https://chatgpt.com/backend-api/codex/",
        "openai_resp",
        "access-token",
        Some(&["gpt-5.5".to_string()]),
        true,
        crate::db::CodexRefresh {
            token: "refresh-token",
            account_id: Some("acct-1"),
            plan: Some("plus"),
            expires_at: 0,
            expect_generation: None,
        },
    )
    .await
    .unwrap();
    crate::db::insert_custom_provider(
        &pool,
        &key,
        "mine",
        "https://api.example.com/v1/",
        "openai",
        Some("sk-test"),
    )
    .await
    .unwrap();
    let worker = crate::db::create_agent(&pool, crate::db::NewAgent::new("Worker"))
        .await
        .unwrap();
    let initial = crate::authorization::store::view(&pool, "u1", Some(&worker.id))
        .await
        .unwrap();
    let grant = crate::authorization::Context {
        grants: vec!["Reserve the moonlight conservatory".into()],
        restrictions: vec![],
    };
    let edit = crate::authorization::Edit {
        owner: "u1".into(),
        revision: initial.revision,
        conversation: Some(worker.id.clone()),
        active: Some(grant.clone()),
        global: Some(grant),
        prefilter: Some(true),
    };
    let stored = crate::authorization::store::edit(&pool, "u1", edit)
        .await
        .unwrap();
    assert!(!stored.active.grants.is_empty());
    // Pinned to the managed model: the scrub drops that row, so the pin
    // must go with it or the restored canvas dispatches it on a BYOK key.
    sqlx::query("UPDATE agents SET model = ? WHERE id = ?")
        .bind("openai_resp::gpt-5.5")
        .bind(&worker.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO settings(key,value) VALUES ('approval_communication_destination:example','fixture')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO messages(id,to_agent,msg_type,payload,processed,created_at,sender_kind,sender_id) VALUES ('receipt',?,'standard','hello',0,1,'user','u1')").bind(&worker.id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO communication_reply_events(message_id,watcher_id,credential_digest,operation,destination,update_id,sent_at,text) VALUES ('receipt','watcher',zeroblob(32),'op','room','1',1,'hello')").execute(&pool).await.unwrap();
    // Private-host approval: valid on the author's LAN, meaningless — and
    // unapproved — anywhere the bundle is imported.
    crate::db::add_agent_host_grant(&pool, &worker.id, "nas.internal", &["10.1.2.3".to_string()])
        .await
        .unwrap();
    // Host-bound rows the export scrub must drop.
    for (sql, bind) in [
        (
            "INSERT INTO authorization_turns(agent,origin) VALUES (?,'receipt')",
            worker.id.as_str(),
        ),
        (
            "INSERT INTO authorization_links(message,origin) VALUES (?,'receipt')",
            "receipt",
        ),
        (
            "INSERT INTO authorization_callbacks(callback,origin) VALUES (?,'receipt')",
            "cb",
        ),
        (
            "INSERT OR IGNORE INTO authorization_conversation(user_id,conversation_id,task_id) \
             VALUES ('u1',?,'task')",
            worker.id.as_str(),
        ),
        (
            "INSERT INTO github_repo_pool(repo_id,repo_full_name,added_at) VALUES (7,?,0)",
            "o/r",
        ),
        (
            "INSERT INTO github_agent_repo(agent_id,repo_id,repo_full_name,added_at) \
             VALUES (?,7,'o/r',0)",
            worker.id.as_str(),
        ),
        (
            "INSERT INTO settings(key,value) VALUES (?,'x')",
            crate::db::REPO_SCOPE_KEY,
        ),
        (
            "INSERT INTO settings(key,value) VALUES (?,'x')",
            crate::mcp::command_allowlist::SETTING_KEY,
        ),
    ] {
        sqlx::query(sql).bind(bind).execute(&pool).await.unwrap();
    }
    // Webhook integration: plaintext token lives in both column and config URL.
    sqlx::query(
            "INSERT INTO integrations \
             (id, kind, node_type, title, config, created_by_kind, created_by_id, webhook_token, created_at, updated_at) \
             VALUES ('int1', 'webhook', 'webhook', 'hook', \
             '{\"kind\":\"webhook\",\"context_prefix\":\"hook\",\"url\":\"/webhooks/whsec_plaintext\"}', \
             'user', 'u1', 'whsec_plaintext', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
    pool
}

const OBSOLETE_GITHUB_TOKEN_MARKER: &str = "synthetic-obsolete-github-login-marker";

async fn seed_obsolete_github_login(pool: &SqlitePool) -> String {
    // Fill overflow pages as well as the row itself.
    let token = OBSOLETE_GITHUB_TOKEN_MARKER.repeat(512);
    sqlx::query(
        "INSERT INTO main.github_connection (id, access_token, scopes, github_login, created_at) \
             VALUES (1, ?, 'repo', 'octocat', 0)",
    )
    .bind(&token)
    .execute(pool)
    .await
    .unwrap();
    token
}
