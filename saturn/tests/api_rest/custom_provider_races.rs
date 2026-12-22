use crate::common::{self, exec, test_credential_key, Api};

use axum::http::StatusCode;
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::{self, Config, ModelOverride, ModelOverridesMap};
use saturn::db::{self, CustomModelMutationError};
use saturn::provider_keys::{ProviderKeys, ProviderName};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::future::Future;
use std::sync::{Arc, RwLock};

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
    let api = Api::login(&app, "test_user").await;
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
            let sql = "UPDATE custom_providers SET encrypted_key = zeroblob(40) WHERE id = ?";
            exec(&state.pool, sql, &[&id]).await;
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
    let body = api.get("/api/v1/models").await.ok();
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

/// Queues both writes behind a held writer lock, then releases it so they
/// contend for the same snapshot.
async fn race_behind_writer<A: Future, B: Future>(
    pool: &SqlitePool,
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    let blocker = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let (mut a, mut b) = (Box::pin(a), Box::pin(b));
    assert!(futures::poll!(&mut a).is_pending());
    assert!(futures::poll!(&mut b).is_pending());
    blocker.commit().await.unwrap();
    tokio::join!(a, b)
}

async fn rename_to_openai(
    pool: &SqlitePool,
    cfg: &Config,
    id: &str,
) -> Result<bool, CustomModelMutationError> {
    let key = test_credential_key();
    let url = "https://vendor.example/v1/";
    db::update_custom_provider_checked(pool, cfg, &key, id, "Renamed", url, "openai", None).await
}

async fn add_contested(
    pool: &SqlitePool,
    cfg: &Config,
    id: &str,
) -> Result<String, CustomModelMutationError> {
    db::insert_custom_model_checked(pool, cfg, id, "contested", "Contested", None).await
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
    let (managed, custom) = race_behind_writer(
        &pool,
        login(&pool, &models),
        add_contested(&pool, &cfg, &id),
    )
    .await;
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
    let rename = rename_to_openai(&pool, &cfg, &renaming);
    let (rename, add) =
        race_behind_writer(&pool, rename, add_contested(&pool, &cfg, &adding)).await;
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
    let api = Api::login(&app, "test_user").await;
    let key = |value: &str| json!({"provider": "groq", "value": value});
    let uri = "/api/v1/provider-keys";
    let published = || {
        let keys = state.provider_keys.read().unwrap();
        keys.get(ProviderName::Groq).map(str::to_owned)
    };

    let (first, second) = tokio::join!(api.post(uri, key("first")), api.post(uri, key("second")));
    first.is(StatusCode::NO_CONTENT);
    second.is(StatusCode::NO_CONTENT);
    let persisted = db::get_system_provider_keys(&state.pool, &state.credential_key)
        .await
        .unwrap();
    assert_eq!(persisted.get(ProviderName::Groq), published().as_deref());

    let delete = api.delete("/api/v1/provider-keys/groq");
    let (post, delete) = tokio::join!(api.post(uri, key("third")), delete);
    post.is(StatusCode::NO_CONTENT);
    delete.is(StatusCode::NO_CONTENT);
    let persisted = db::get_system_provider_keys(&state.pool, &state.credential_key)
        .await
        .unwrap();
    assert_eq!(persisted.get(ProviderName::Groq), published().as_deref());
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
    let rename = rename_to_openai(&pool, &cfg, &id);
    let (rename, add) = race_behind_writer(&pool, rename, add_contested(&pool, &cfg, &id)).await;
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
    let trigger = "CREATE TRIGGER refuse_rename BEFORE UPDATE ON custom_providers \
                   BEGIN SELECT RAISE(ABORT, 'fixture'); END";
    exec(&pool, trigger, &[]).await;
    let renamed = rename_to_openai(&pool, &Config::default(), &id).await;
    assert!(renamed.is_err());
    assert_eq!(
        db::get_setting(&pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("openai_resp::contested")
    );
    let stored = db::get_custom_provider(&pool, &id).await.unwrap().unwrap();
    assert_eq!(stored.wire_protocol, "openai_resp");
}

#[tokio::test]
async fn deleting_an_unset_provider_key_names_the_missing_provider() {
    let (api, _pool) = Api::authed().await;
    for provider in ProviderName::all() {
        let uri = format!("/api/v1/provider-keys/{}", provider.as_str());
        let body = api
            .delete(&uri)
            .await
            .code(StatusCode::NOT_FOUND, "not_found");
        assert_eq!(
            body["error"],
            format!("no provider key set for '{}'", provider.as_str())
        );
    }
}

#[tokio::test]
async fn protocol_collision_precedes_url_validation_and_preserves_pins() {
    let (app, state) = common::test_app_with_config_and_state(Config::default()).await;
    let api = Api::login(&app, "test_user").await;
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

    let body = json!({
        "display_name": "Renamed",
        "base_url": "not-a-url",
        "wire_protocol": "openai"
    });
    api.put(&format!("/api/v1/custom-providers/{renaming}"), body)
        .await
        .code(StatusCode::CONFLICT, "genai_name_taken");
    let stored = db::get_custom_provider(&state.pool, &renaming).await;
    assert_eq!(stored.unwrap().unwrap().wire_protocol, "gemini");
    assert_eq!(
        db::get_setting(&state.pool, "tier_powerful")
            .await
            .unwrap()
            .as_deref(),
        Some("gemini::contested")
    );
}
