use super::*;
use crate::credentials::{decrypt, CredentialKey};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

fn key() -> CredentialKey {
    CredentialKey::from_secret("managed-provider-test-key")
}

async fn pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(":memory:")
                .foreign_keys(true),
        )
        .await
        .unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    pool
}

async fn login(pool: &SqlitePool, owner: &str, access: &str, refresh: &str) -> String {
    let (wire, endpoint, model) = match owner {
        "codex" => (
            "openai_resp",
            "https://chatgpt.com/backend-api/codex/",
            "gpt-test",
        ),
        "claude" => ("anthropic", "https://api.anthropic.com/", "claude-test"),
        _ => panic!("unsupported test owner"),
    };
    save_managed_provider_login(
        pool,
        &key(),
        owner,
        owner,
        endpoint,
        wire,
        access,
        Some(&[model.to_string()]),
        true,
        CodexRefresh {
            token: refresh,
            account_id: Some(owner),
            plan: Some("subscription"),
            expires_at: 100,
            expect_generation: None,
        },
    )
    .await
    .unwrap()
    .unwrap()
}

async fn refresh(pool: &SqlitePool, generation: &str, access: &str, token: &str) -> Option<String> {
    save_managed_provider_login(
        pool,
        &key(),
        "claude",
        "Claude",
        "https://api.anthropic.com/",
        "anthropic",
        access,
        None,
        false,
        CodexRefresh {
            token,
            account_id: None,
            plan: None,
            expires_at: 200,
            expect_generation: Some(generation),
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn claude_migration_preserves_codex_and_enforces_single_account() {
    let pool = pool().await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    sqlx::raw_sql("DROP TABLE claude_auth; DELETE FROM schema_migrations WHERE id = 28;")
        .execute(&pool)
        .await
        .unwrap();

    crate::db::run_migrations(&pool).await.unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    assert_eq!(
        get_codex_refresh_state(&pool, &key())
            .await
            .unwrap()
            .unwrap()
            .0,
        "codex-refresh"
    );
    assert!(get_claude_auth(&pool).await.unwrap().is_none());
    login(&pool, "claude", "access", "refresh").await;
    assert!(sqlx::query("INSERT INTO claude_auth SELECT 2, encrypted_refresh, account_id, plan, expires_at, refresh_failed, generation, updated_at FROM claude_auth")
        .execute(&pool).await.is_err());
    let applied: i64 = sqlx::query_scalar("SELECT MAX(id) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied, crate::db::LATEST_MIGRATION_ID);
}

#[tokio::test]
async fn claude_rotation_encrypts_both_tokens_and_preserves_identity_and_catalog() {
    let pool = pool().await;
    let id = login(&pool, "claude", "access-one", "refresh-one").await;
    let codex_id = login(&pool, "codex", "codex-access", "codex-refresh").await;
    let (_, generation) = get_claude_refresh_state(&pool, &key())
        .await
        .unwrap()
        .unwrap();
    assert!(mark_claude_refresh_failed_for(&pool, &generation)
        .await
        .unwrap());
    assert_eq!(
        refresh(&pool, &generation, "access-two", "refresh-two").await,
        Some(id.clone())
    );

    let (token, updated_generation) = get_claude_refresh_state(&pool, &key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(token, "refresh-two");
    assert_ne!(generation, updated_generation);
    let blob: Vec<u8> =
        sqlx::query_scalar("SELECT encrypted_refresh FROM claude_auth WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(blob, b"refresh-two");
    assert_eq!(decrypt(&key(), &blob).unwrap(), "refresh-two");
    let access_blob: Vec<u8> =
        sqlx::query_scalar("SELECT encrypted_key FROM custom_providers WHERE id = ?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(access_blob, b"access-two");
    assert_eq!(decrypt(&key(), &access_blob).unwrap(), "access-two");
    let auth = get_claude_auth(&pool).await.unwrap().unwrap();
    assert_eq!(auth.account_id.as_deref(), Some("claude"));
    assert_eq!(auth.plan.as_deref(), Some("subscription"));
    assert_eq!(auth.expires_at, 200);
    assert!(!auth.refresh_failed);
    let public_auth = serde_json::to_value(auth).unwrap();
    assert_eq!(public_auth.as_object().unwrap().len(), 5);
    assert!(public_auth.get("encrypted_refresh").is_none());
    assert!(public_auth.get("generation").is_none());
    assert_eq!(list_custom_models(&pool, &id).await.unwrap().len(), 1);
    assert_eq!(list_custom_models(&pool, &codex_id).await.unwrap().len(), 1);
    assert_eq!(
        get_managed_provider_access_token(&pool, &key(), "codex")
            .await
            .unwrap()
            .as_deref(),
        Some("codex-access")
    );
}

#[tokio::test]
async fn stale_claude_refresh_cannot_overwrite_relogin_or_resurrect_logout() {
    let pool = pool().await;
    login(&pool, "claude", "old-access", "old-refresh").await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    let (_, old_generation) = get_claude_refresh_state(&pool, &key())
        .await
        .unwrap()
        .unwrap();
    delete_codex_login(&pool, "claude").await.unwrap();
    login(&pool, "claude", "new-access", "new-refresh").await;

    assert!(
        refresh(&pool, &old_generation, "stale-access", "stale-refresh")
            .await
            .is_none()
    );
    assert!(!mark_claude_refresh_failed_for(&pool, &old_generation)
        .await
        .unwrap());
    assert!(
        !get_claude_auth(&pool)
            .await
            .unwrap()
            .unwrap()
            .refresh_failed
    );
    assert_eq!(
        get_managed_provider_access_token(&pool, &key(), "claude")
            .await
            .unwrap()
            .as_deref(),
        Some("new-access")
    );
    assert_eq!(
        get_claude_refresh_state(&pool, &key())
            .await
            .unwrap()
            .unwrap()
            .0,
        "new-refresh"
    );
    delete_codex_login(&pool, "claude").await.unwrap();
    assert!(
        refresh(&pool, &old_generation, "stale-access", "stale-refresh")
            .await
            .is_none()
    );
    assert!(get_claude_auth(&pool).await.unwrap().is_none());
    assert!(get_managed_provider_access_token(&pool, &key(), "claude")
        .await
        .unwrap()
        .is_none());
    assert!(get_codex_auth(&pool).await.unwrap().is_some());
}

#[tokio::test]
async fn orphaned_claude_refresh_cleanup_does_not_remove_codex_auth() {
    let pool = pool().await;
    login(&pool, "claude", "access", "refresh").await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    let (_, generation) = get_claude_refresh_state(&pool, &key())
        .await
        .unwrap()
        .unwrap();
    delete_managed_provider(&pool, "claude").await.unwrap();
    assert!(get_claude_auth(&pool).await.unwrap().is_some());
    assert!(refresh(&pool, &generation, "stale-access", "stale-refresh")
        .await
        .is_none());
    assert!(get_claude_auth(&pool).await.unwrap().is_none());
    assert_eq!(
        get_codex_refresh_state(&pool, &key())
            .await
            .unwrap()
            .unwrap()
            .0,
        "codex-refresh"
    );
}

#[tokio::test]
async fn managed_deletions_clear_only_the_owners_credential_and_model_pins() {
    for owner in ["claude", "codex"] {
        for by_id in [false, true] {
            let pool = pool().await;
            let claude = login(&pool, "claude", "access", "refresh").await;
            let codex = login(&pool, "codex", "codex-access", "codex-refresh").await;
            let (removed, kept, model) = match owner {
                "claude" => (&claude, &codex, "anthropic::claude-test"),
                _ => (&codex, &claude, "openai_resp::gpt-test"),
            };
            sqlx::query("INSERT INTO agents (id, title, model, last_activity, created_at) VALUES ('pinned', 'Pinned', ?, 0, 0)")
                .bind(model).execute(&pool).await.unwrap();
            if by_id {
                assert!(delete_provider_with_credential(&pool, removed)
                    .await
                    .unwrap());
            } else {
                delete_codex_login(&pool, owner).await.unwrap();
            }
            assert_eq!(
                get_codex_auth(&pool).await.unwrap().is_some(),
                owner != "codex"
            );
            assert_eq!(
                get_claude_auth(&pool).await.unwrap().is_some(),
                owner != "claude"
            );
            let providers = list_custom_providers_with_key_status(&pool).await.unwrap();
            assert_eq!(providers.len(), 1);
            assert_eq!(&providers[0].0.id, kept);
            let model: Option<String> =
                sqlx::query_scalar("SELECT model FROM agents WHERE id = 'pinned'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(model.is_none());
        }
    }
}

#[tokio::test]
async fn managed_model_filters_independently_withhold_owners_without_byok_fallback() {
    let pool = pool().await;
    login(&pool, "claude", "claude-access", "claude-refresh").await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    let byok = insert_custom_provider(
        &pool,
        &key(),
        "BYOK",
        "https://example.com/",
        "openai",
        Some("byok-key"),
    )
    .await
    .unwrap();
    insert_custom_model(&pool, &byok, "byok-test", "BYOK", None)
        .await
        .unwrap();
    for codex in [false, true] {
        for claude in [false, true] {
            let enabled = ManagedProviders { codex, claude };
            let overrides = list_custom_model_overrides(&pool, &key(), enabled)
                .await
                .unwrap();
            assert_eq!(overrides.len(), 3);
            let discovery = list_custom_models_for_discovery(&pool, enabled)
                .await
                .unwrap();
            let keyed = keyed_custom_model_names(&pool, enabled).await.unwrap();
            for (name, is_enabled, is_claude) in [
                ("anthropic::claude-test", claude, true),
                ("openai_resp::gpt-test", codex, false),
                ("openai::byok-test", true, false),
            ] {
                let (_, value) = overrides.iter().find(|(n, _)| n == name).unwrap();
                assert_eq!(value.deny, !is_enabled, "{name}");
                assert_eq!(value.resolved_key.is_some(), is_enabled, "{name}");
                assert_eq!(value.claude_oauth, is_claude, "{name}");
                if !is_enabled {
                    assert!(value.endpoint.is_none());
                    assert!(value.byok_provider.is_none());
                    assert!(value.api_key_env.is_none());
                }
                assert_eq!(
                    discovery.iter().any(|m| m.genai_name == name),
                    is_enabled,
                    "{name}"
                );
                assert_eq!(keyed.iter().any(|n| n == name), is_enabled, "{name}");
            }
        }
    }
    assert_eq!(
        list_custom_models_for_discovery(&pool, true)
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        list_custom_models_for_discovery(&pool, false)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        keyed_custom_model_names(&pool, true).await.unwrap().len(),
        3
    );
    assert_eq!(
        keyed_custom_model_names(&pool, false).await.unwrap().len(),
        1
    );
    assert!(ManagedProviders::from(true).enabled("claude"));
    assert!(ManagedProviders::from(true).enabled("codex"));
    assert!(!ManagedProviders::from(true).enabled("unknown"));
    assert_eq!(
        list_custom_model_overrides(&pool, &key(), false)
            .await
            .unwrap()
            .iter()
            .filter(|(_, value)| value.deny)
            .count(),
        2
    );
}

#[tokio::test]
async fn unusable_claude_credentials_fail_closed_without_affecting_codex() {
    let pool = pool().await;
    let claude = login(&pool, "claude", "claude-access", "claude-refresh").await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    let wrong_key = CredentialKey::from_secret("unrelated-key");
    assert!(get_claude_refresh_state(&pool, &wrong_key)
        .await
        .unwrap()
        .is_none());
    assert!(
        get_claude_auth(&pool)
            .await
            .unwrap()
            .unwrap()
            .refresh_failed
    );
    assert!(!get_codex_auth(&pool).await.unwrap().unwrap().refresh_failed);
    sqlx::query("UPDATE custom_providers SET encrypted_key = X'00' WHERE id = ?")
        .bind(&claude)
        .execute(&pool)
        .await
        .unwrap();
    let overrides = list_custom_model_overrides(&pool, &key(), true)
        .await
        .unwrap();
    let (_, claude) = overrides
        .iter()
        .find(|(n, _)| n == "anthropic::claude-test")
        .unwrap();
    assert!(claude.deny);
    assert!(claude.claude_oauth);
    assert!(claude.resolved_key.is_none());
    assert!(get_managed_provider_access_token(&pool, &key(), "claude")
        .await
        .unwrap()
        .is_none());
    let (_, codex) = overrides
        .iter()
        .find(|(n, _)| n == "openai_resp::gpt-test")
        .unwrap();
    assert!(!codex.deny);
    assert_eq!(codex.resolved_key.as_deref(), Some("codex-access"));
}

#[tokio::test]
async fn unsupported_managed_owners_cannot_select_auth_tables_or_dispatch() {
    let pool = pool().await;
    login(&pool, "codex", "codex-access", "codex-refresh").await;
    login(&pool, "claude", "claude-access", "claude-refresh").await;
    let unknown = "claude_auth; DELETE FROM codex_auth";
    assert!(save_managed_provider_login(
        &pool,
        &key(),
        unknown,
        "Unknown",
        "https://example.com/",
        "anthropic",
        "unknown-access",
        None,
        true,
        CodexRefresh {
            token: "unknown-refresh",
            account_id: None,
            plan: None,
            expires_at: 0,
            expect_generation: None,
        },
    )
    .await
    .is_err());
    assert!(delete_codex_login(&pool, unknown).await.is_err());
    let id = insert_custom_provider(
        &pool,
        &key(),
        "Unknown",
        "https://example.com/",
        "anthropic",
        Some("unknown-access"),
    )
    .await
    .unwrap();
    insert_custom_model(&pool, &id, "unknown-model", "Unknown", None)
        .await
        .unwrap();
    sqlx::query("UPDATE custom_providers SET managed_by = ? WHERE id = ?")
        .bind(unknown)
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let overrides = list_custom_model_overrides(&pool, &key(), true)
        .await
        .unwrap();
    let (_, value) = overrides
        .iter()
        .find(|(n, _)| n == "anthropic::unknown-model")
        .unwrap();
    assert!(value.deny);
    assert!(!value.claude_oauth);
    assert!(value.resolved_key.is_none());
    assert!(list_custom_models_for_discovery(&pool, true)
        .await
        .unwrap()
        .iter()
        .all(|m| m.genai_name != "anthropic::unknown-model"));
    assert!(!keyed_custom_model_names(&pool, true)
        .await
        .unwrap()
        .iter()
        .any(|n| n == "anthropic::unknown-model"));
    assert!(delete_provider_with_credential(&pool, &id).await.is_err());
    assert_eq!(
        get_codex_refresh_state(&pool, &key())
            .await
            .unwrap()
            .unwrap()
            .0,
        "codex-refresh"
    );
    assert_eq!(
        get_claude_refresh_state(&pool, &key())
            .await
            .unwrap()
            .unwrap()
            .0,
        "claude-refresh"
    );
}
