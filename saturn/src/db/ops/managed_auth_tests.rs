use super::*;
use crate::credentials::CredentialKey;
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

async fn login(pool: &SqlitePool) -> String {
    let owner = "codex";
    let endpoint = "https://chatgpt.com/backend-api/codex/";
    let wire = "openai_resp";
    let model = "gpt-test";
    let access = "codex-access";
    let refresh = "codex-refresh";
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

#[tokio::test]
async fn managed_deletions_clear_credential_and_model_pins() {
    for by_id in [false, true] {
        let pool = pool().await;
        let removed = login(&pool).await;
        let model = "openai_resp::gpt-test";
        sqlx::query("INSERT INTO agents (id, title, model, last_activity, created_at) VALUES ('pinned', 'Pinned', ?, 0, 0)")
                .bind(model).execute(&pool).await.unwrap();
        if by_id {
            assert!(delete_provider_with_credential(&pool, &removed)
                .await
                .unwrap());
        } else {
            delete_codex_login(&pool, "codex").await.unwrap();
        }
        assert!(get_codex_auth(&pool).await.unwrap().is_none());
        assert!(list_custom_providers_with_key_status(&pool)
            .await
            .unwrap()
            .is_empty());
        let model: Option<String> =
            sqlx::query_scalar("SELECT model FROM agents WHERE id = 'pinned'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(model.is_none());
    }
}

#[tokio::test]
async fn managed_model_filters_withhold_codex_without_byok_fallback() {
    let pool = pool().await;
    login(&pool).await;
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
    for enabled in [false, true] {
        let overrides = list_custom_model_overrides(&pool, &key(), enabled)
            .await
            .unwrap();
        assert_eq!(overrides.len(), 2);
        let discovery = list_custom_models_for_discovery(&pool, enabled)
            .await
            .unwrap();
        let keyed = keyed_custom_model_names(&pool, enabled).await.unwrap();
        for (name, is_enabled) in [
            ("openai_resp::gpt-test", enabled),
            ("openai::byok-test", true),
        ] {
            let (_, value) = overrides.iter().find(|(n, _)| n == name).unwrap();
            assert_eq!(value.deny, !is_enabled, "{name}");
            assert_eq!(value.resolved_key.is_some(), is_enabled, "{name}");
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

#[tokio::test]
async fn unsupported_managed_owners_cannot_select_auth_tables_or_dispatch() {
    let pool = pool().await;
    login(&pool).await;
    let unknown = "unknown; DELETE FROM codex_auth";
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
}

#[tokio::test]
async fn retired_login_preserves_pins_without_letting_new_providers_inherit_them() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::run_migrations_through(&pool, 46).await.unwrap();
    sqlx::raw_sql("INSERT INTO custom_providers VALUES ('a','Claude','https://api.anthropic.com','anthropic',x'01',1,'claude');
        INSERT INTO custom_models VALUES ('m','a','model-a','A',NULL,1);
        INSERT INTO settings (key,value) VALUES ('tier_normal','anthropic::model-a');
        INSERT INTO agents (id,title,model,last_activity,created_at) VALUES ('pinned','Pinned','anthropic::model-a',0,0);
        CREATE TABLE legacy_p2_custom_providers_123 AS SELECT * FROM custom_providers;
        CREATE TABLE legacy_p2_custom_models_123 AS SELECT * FROM custom_models;
        UPDATE legacy_p2_custom_models_123 SET model_id='inactive-only';
        CREATE TABLE legacy_p2_claude_auth_123 AS SELECT * FROM claude_auth;
        INSERT INTO custom_providers VALUES ('b','Custom','https://example.com','anthropic',x'02',2,NULL);
        INSERT INTO custom_models VALUES ('n','b','model-a','A',NULL,1);")
        .execute(&pool).await.unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS(SELECT 1 FROM legacy_p2_custom_providers_123)
        AND NOT EXISTS(SELECT 1 FROM legacy_p2_custom_models_123)
        AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='legacy_p2_claude_auth_123')
        AND EXISTS(SELECT 1 FROM custom_providers WHERE id='b' AND encrypted_key=x'02')
        AND EXISTS(SELECT 1 FROM custom_models WHERE id='n')
        AND EXISTS(SELECT 1 FROM agents WHERE model='anthropic::model-a')
        AND EXISTS(SELECT 1 FROM settings WHERE key='tier_normal' AND value='anthropic::model-a')"
    )
    .fetch_one(&pool)
    .await
    .unwrap());
    let overrides = list_custom_model_overrides(&pool, &key(), false)
        .await
        .unwrap();
    assert_eq!(overrides.len(), 1);
    let (name, entry) = &overrides[0];
    assert_eq!(name, "anthropic::model-a");
    assert!(entry.retired && entry.deny);
    assert!(entry.resolved_key.is_none() && entry.endpoint.is_none());
    assert!(list_custom_models_for_discovery(&pool, true)
        .await
        .unwrap()
        .is_empty());
    assert!(delete_provider_with_credential(&pool, "b").await.unwrap());
    assert_eq!(
        get_setting(&pool, "tier_normal").await.unwrap().as_deref(),
        Some("anthropic::model-a")
    );
    let config = crate::config::Config::default();
    let custom = insert_custom_provider(
        &pool,
        &key(),
        "Claude",
        "https://example.com/",
        "anthropic",
        Some("byok"),
    )
    .await
    .unwrap();
    assert!(matches!(
        insert_custom_model_checked(&pool, &config, &custom, "model-a", "A", None).await,
        Err(CustomModelMutationError::NameTaken)
    ));
    insert_custom_model_checked(&pool, &config, &custom, "model-b", "B", None)
        .await
        .unwrap();
    let other = insert_custom_provider(
        &pool,
        &key(),
        "Other",
        "https://example.com/",
        "openai",
        Some("byok"),
    )
    .await
    .unwrap();
    insert_custom_model_checked(&pool, &config, &other, "model-a", "A", None)
        .await
        .unwrap();
    assert!(wire_protocol_change_collides(&pool, &other, "anthropic")
        .await
        .unwrap());
}
