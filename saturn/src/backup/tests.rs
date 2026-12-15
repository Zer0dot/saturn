use super::*;
use crate::config::DatabaseConfig;

mod export;
mod positions;
mod publication;
mod round_trip;
mod staging;

async fn assert_no_communication_authority(pool: &SqlitePool) {
    let authority: i64 = sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM authorization_global) + (SELECT COUNT(*) FROM authorization_history) + (SELECT COUNT(*) FROM authorization_inputs)")
        .fetch_one(pool).await.unwrap();
    assert_eq!(authority, 0);
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM settings WHERE key GLOB 'approval_communication_destination:*'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed FROM communication_reply_events WHERE message_id='receipt'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(consumed);
}

async fn seed_runtime_db(path: &str) -> SqlitePool {
    let cfg = DatabaseConfig {
        path: path.to_string(),
        ..Default::default()
    };
    let pool = crate::create_pool(&cfg).await.unwrap();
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
    crate::db::save_managed_provider_login(
        &pool,
        &key,
        "claude",
        "Claude",
        crate::claude_oauth::BASE_URL,
        "anthropic",
        "claude-access",
        Some(&["claude-opus-4-8".into()]),
        true,
        crate::db::CodexRefresh {
            token: "claude-refresh",
            account_id: None,
            plan: None,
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
    let worker =
        crate::db::create_agent(&pool, "Worker", None, None, None, None, None, None, false)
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
