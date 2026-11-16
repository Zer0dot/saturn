use crate::common;

use axum::http::{Method, StatusCode};
use common::{body_json, get_req, json_req, make_test_cookie, test_credential_key};
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::{self, Config, ModelOverride, ModelOverridesMap};
use saturn::db::{self, CustomModelMutationError};
use saturn::provider_keys::{ProviderKeys, ProviderName};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::sync::{Arc, RwLock};
use tower::ServiceExt;

async fn provider(pool: &SqlitePool, wire: &str, key: Option<&str>) -> String {
    db::insert_custom_provider(
        pool,
        &test_credential_key(),
        "Vendor",
        "https://vendor.example/v1/",
        wire,
        key,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn unusable_custom_keys_deny_native_fallback_and_preserve_pins() {
    let (app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    state
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "native-key".into());
    for (slug, key) in [
        ("missing", None),
        ("corrupt", Some("key")),
        ("blank", Some("  ")),
    ] {
        let id = provider(&state.pool, "openai", key).await;
        db::insert_custom_model(&state.pool, &id, slug, slug, None)
            .await
            .unwrap();
        if slug == "corrupt" {
            sqlx::query("UPDATE custom_providers SET encrypted_key = ? WHERE id = ?")
                .bind(vec![0u8; 40])
                .bind(&id)
                .execute(&state.pool)
                .await
                .unwrap();
        }
    }
    db::set_setting(&state.pool, "tier_powerful", "openai::corrupt")
        .await
        .unwrap();
    let mut published = config::build_models_overrides(&state.config.merged_models());
    let custom = db::list_custom_model_overrides(
        &state.pool,
        &state.credential_key,
        state.config.selfhost.codex_oauth,
    )
    .await
    .unwrap();
    config::overlay_custom_models(&mut published, custom);
    {
        let mut overrides = state.models_overrides.write().unwrap();
        *overrides = published;
    }
    saturn::api::heal_broken_tiers(&state).await;
    let overrides = state.models_overrides.read().unwrap().clone();
    for slug in ["missing", "corrupt", "blank"] {
        let name = format!("openai::{slug}");
        assert!(overrides[&name].deny);
        assert!(matches!(
            config::resolve_byok_auth(&overrides, &state.provider_keys, &name, AdapterKind::OpenAI),
            Some(AuthData::None)
        ));
        assert!(saturn::executor::check_provider_key_required(
            &name,
            &state.provider_keys,
            &overrides
        )
        .is_some());
    }
    assert_eq!(
        db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai::corrupt")
    );
    assert_eq!(
        db::all_custom_model_names(&state.pool).await.unwrap().len(),
        3
    );
    let response = app
        .oneshot(get_req("/api/v1/models", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let custom: Vec<_> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["source"] == "custom")
        .collect();
    assert_eq!(custom.len(), 3);
    assert!(custom.iter().all(|m| m["dispatchable"] == false));
}

#[test]
fn denied_first_owner_is_sticky_but_explicit_operator_auth_wins() {
    let name = "openai::owned".to_string();
    let denied = ModelOverride {
        deny: true,
        ..Default::default()
    };
    let keyed = ModelOverride {
        resolved_key: Some("custom-key".into()),
        ..Default::default()
    };
    let mut map = ModelOverridesMap::new();
    config::overlay_custom_models(
        &mut map,
        vec![(name.clone(), denied.clone()), (name.clone(), keyed)],
    );
    assert!(map[&name].deny);
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    assert!(matches!(
        config::resolve_byok_auth(&map, &keys, &name, AdapterKind::OpenAI),
        Some(AuthData::None)
    ));
    for entry in [
        ModelOverride {
            api_key_env: Some("OPERATOR_KEY".into()),
            ..Default::default()
        },
        ModelOverride {
            byok_provider: Some(ProviderName::Moonshot),
            ..Default::default()
        },
    ] {
        let mut map = ModelOverridesMap::from([(name.clone(), entry)]);
        config::overlay_custom_models(&mut map, vec![(name.clone(), denied.clone())]);
        assert!(!map[&name].deny);
    }
}

async fn concurrent_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("providers.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(3)
        .connect_with(options)
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    (dir, pool)
}

async fn login(pool: &SqlitePool, models: &[String]) -> Result<Option<String>, db::SaveLoginError> {
    db::save_managed_provider_login(
        pool,
        &test_credential_key(),
        "codex",
        "Codex",
        "https://vendor.example/v1/",
        "openai_resp",
        "managed-key",
        Some(models),
        true,
        db::CodexRefresh {
            token: "refresh",
            account_id: None,
            plan: None,
            expires_at: i64::MAX,
            expect_generation: None,
        },
    )
    .await
}

#[tokio::test]
async fn managed_and_custom_claims_cannot_both_commit() {
    let (_dir, pool) = concurrent_pool().await;
    let id = provider(&pool, "openai_resp", Some("custom-key")).await;
    let cfg = Config::default();
    let models = vec!["contested".to_string()];
    let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut managed = Box::pin(login(&pool, &models));
    let mut custom = Box::pin(db::insert_custom_model_checked(
        &pool,
        &cfg,
        &id,
        "contested",
        "Contested",
        None,
    ));
    assert!(futures::poll!(&mut managed).is_pending());
    assert!(futures::poll!(&mut custom).is_pending());
    blocker.commit().await.unwrap();
    let (managed, custom) = tokio::join!(managed, custom);
    assert_ne!(managed.is_ok(), custom.is_ok());
    match (managed, custom) {
        (Ok(Some(_)), Err(CustomModelMutationError::NameTaken)) => {}
        (Err(db::SaveLoginError::CatalogCollisionExhausted), Ok(_)) => {}
        result => panic!("unexpected claim results: {result:?}"),
    }
    assert_eq!(
        db::all_custom_model_names(&pool).await.unwrap(),
        vec!["openai_resp::contested"]
    );
}

#[tokio::test]
async fn registration_racing_protocol_rename_has_one_owner_and_atomic_pins() {
    let (_dir, pool) = concurrent_pool().await;
    let renaming = provider(&pool, "gemini", Some("custom-key")).await;
    let adding = provider(&pool, "openai", Some("other-key")).await;
    db::insert_custom_model(&pool, &renaming, "contested", "Contested", None)
        .await
        .unwrap();
    db::set_setting(&pool, "tier_powerful", "gemini::contested")
        .await
        .unwrap();
    let cfg = Config::default();
    let key = test_credential_key();
    let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut rename = Box::pin(db::update_custom_provider_checked(
        &pool,
        &cfg,
        &key,
        &renaming,
        "Renamed",
        "https://vendor.example/v1/",
        "openai",
        None,
    ));
    let mut add = Box::pin(db::insert_custom_model_checked(
        &pool,
        &cfg,
        &adding,
        "contested",
        "Contested",
        None,
    ));
    assert!(futures::poll!(&mut rename).is_pending());
    assert!(futures::poll!(&mut add).is_pending());
    blocker.commit().await.unwrap();
    let (rename, add) = tokio::join!(rename, add);
    let renamed = rename.is_ok();
    assert_ne!(renamed, add.is_ok());
    let rejected = if renamed {
        add.unwrap_err()
    } else {
        rename.unwrap_err()
    };
    assert!(matches!(rejected, CustomModelMutationError::NameTaken));
    let names = db::all_custom_model_names(&pool).await.unwrap();
    assert_eq!(
        names.iter().filter(|n| *n == "openai::contested").count(),
        1
    );
    assert_eq!(
        db::get_setting(&pool, "tier_powerful").await.unwrap(),
        if renamed {
            None
        } else {
            Some("gemini::contested".into())
        }
    );
}

#[tokio::test]
async fn key_post_post_and_post_delete_publish_the_committed_value() {
    let (app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let first = app.clone().oneshot(json_req(
        Method::POST,
        "/api/v1/provider-keys",
        &cookie,
        &serde_json::json!({"provider":"groq", "value":"first"}),
    ));
    let second = app.clone().oneshot(json_req(
        Method::POST,
        "/api/v1/provider-keys",
        &cookie,
        &serde_json::json!({"provider":"groq", "value":"second"}),
    ));
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(second.unwrap().status(), StatusCode::NO_CONTENT);
    let persisted = db::get_system_provider_keys(&state.pool, &state.credential_key)
        .await
        .unwrap();
    assert_eq!(
        persisted.get(ProviderName::Groq),
        state.provider_keys.read().unwrap().get(ProviderName::Groq)
    );
    let post = app.clone().oneshot(json_req(
        Method::POST,
        "/api/v1/provider-keys",
        &cookie,
        &serde_json::json!({"provider":"groq", "value":"third"}),
    ));
    let delete = app.oneshot(common::req(
        Method::DELETE,
        "/api/v1/provider-keys/groq",
        &cookie,
    ));
    let (post, delete) = tokio::join!(post, delete);
    assert_eq!(post.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(delete.unwrap().status(), StatusCode::NO_CONTENT);
    let persisted = db::get_system_provider_keys(&state.pool, &state.credential_key)
        .await
        .unwrap();
    assert_eq!(
        persisted.get(ProviderName::Groq),
        state.provider_keys.read().unwrap().get(ProviderName::Groq)
    );
}

#[tokio::test]
async fn concurrent_add_and_same_provider_rename_cannot_mint_a_reserved_name() {
    let (_dir, pool) = concurrent_pool().await;
    let id = provider(&pool, "openai_resp", Some("custom-key")).await;
    let mut cfg = Config::default();
    cfg.models.insert(
        "reserved".into(),
        config::ModelConfig {
            adapter: "openai".into(),
            model_name: "contested".into(),
            endpoint: None,
            api_key_env: Some("OPERATOR_KEY".into()),
            byok_provider: None,
        },
    );
    let key = test_credential_key();
    let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut rename = Box::pin(db::update_custom_provider_checked(
        &pool,
        &cfg,
        &key,
        &id,
        "Renamed",
        "https://vendor.example/v1/",
        "openai",
        None,
    ));
    let mut add = Box::pin(db::insert_custom_model_checked(
        &pool,
        &cfg,
        &id,
        "contested",
        "Contested",
        None,
    ));
    assert!(futures::poll!(&mut rename).is_pending());
    assert!(futures::poll!(&mut add).is_pending());
    blocker.commit().await.unwrap();
    let (rename, add) = tokio::join!(rename, add);
    assert_ne!(rename.is_ok(), add.is_ok());
    let rejected = match rename {
        Ok(_) => add.unwrap_err(),
        Err(error) => error,
    };
    assert!(matches!(rejected, CustomModelMutationError::NameReserved));
    assert!(!db::all_custom_model_names(&pool)
        .await
        .unwrap()
        .contains(&"openai::contested".into()));
}

#[tokio::test]
async fn failed_protocol_update_rolls_back_pin_cleanup() {
    let pool = common::test_pool().await;
    let id = provider(&pool, "openai_resp", Some("custom-key")).await;
    db::insert_custom_model(&pool, &id, "contested", "Contested", None)
        .await
        .unwrap();
    db::set_setting(&pool, "tier_powerful", "openai_resp::contested")
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_rename BEFORE UPDATE ON custom_providers BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&pool).await.unwrap();
    assert!(db::update_custom_provider_checked(
        &pool,
        &Config::default(),
        &test_credential_key(),
        &id,
        "Renamed",
        "https://vendor.example/v1/",
        "openai",
        None,
    )
    .await
    .is_err());
    assert_eq!(
        db::get_setting(&pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::contested")
    );
    assert_eq!(
        db::get_custom_provider(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .wire_protocol,
        "openai_resp"
    );
}

#[tokio::test]
async fn deleting_an_unset_provider_key_names_the_missing_provider() {
    let (app, _pool, cookie) = common::test_app_authed().await;
    for provider in ProviderName::all() {
        let response = app
            .clone()
            .oneshot(common::req(
                Method::DELETE,
                &format!("/api/v1/provider-keys/{}", provider.as_str()),
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert_eq!(body["code"], "not_found");
        assert_eq!(
            body["error"],
            format!("no provider key set for '{}'", provider.as_str())
        );
    }
}

#[tokio::test]
async fn protocol_collision_precedes_url_validation_and_preserves_pins() {
    let (app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let renaming = provider(&state.pool, "gemini", Some("custom-key")).await;
    let owner = provider(&state.pool, "openai", Some("other-key")).await;
    for id in [&renaming, &owner] {
        db::insert_custom_model(&state.pool, id, "contested", "Contested", None)
            .await
            .unwrap();
    }
    db::set_setting(&state.pool, "tier_powerful", "gemini::contested")
        .await
        .unwrap();

    let response = app
        .oneshot(json_req(
            Method::PUT,
            &format!("/api/v1/custom-providers/{renaming}"),
            &cookie,
            &serde_json::json!({
                "display_name": "Renamed",
                "base_url": "not-a-url",
                "wire_protocol": "openai"
            }),
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "genai_name_taken");
    assert_eq!(
        db::get_custom_provider(&state.pool, &renaming)
            .await
            .unwrap()
            .unwrap()
            .wire_protocol,
        "gemini"
    );
    assert_eq!(
        db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("gemini::contested")
    );
}
