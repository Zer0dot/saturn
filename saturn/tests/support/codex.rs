//! Codex sign-in fixtures shared by the `codex_callback` and `codex_oauth`
//! test binaries.
#![allow(dead_code)]

use crate::common::{exec, scalar, test_credential_key};
use saturn::api::AppState;
use saturn::db::{self, CodexRefresh, SaveLoginError};
use sqlx::SqlitePool;

pub const CHATGPT_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/";
pub const EXAMPLE_URL: &str = "https://api.example.com/v1/";
pub const GATEWAY_URL: &str = "https://1.1.1.1/v1/";

/// One `save_managed_provider_login` call for the `codex` row.
pub struct Login<'a> {
    pub access: &'a str,
    pub refresh: &'a str,
    pub models: Option<&'a [&'a str]>,
    pub create: bool,
    pub account: Option<&'a str>,
    pub plan: Option<&'a str>,
    pub expires_in: i64,
    pub expect_generation: Option<&'a str>,
}

impl<'a> Login<'a> {
    /// A completed sign-in as `acct-1` on `plus`; always creates the row.
    pub fn sign_in(access: &'a str, refresh: &'a str, models: &'a [&'a str]) -> Self {
        Self {
            access,
            refresh,
            models: Some(models),
            create: true,
            account: Some("acct-1"),
            plan: Some("plus"),
            expires_in: 3600,
            expect_generation: None,
        }
    }

    /// What the refresh loop saves: never creates, carries no id_token
    /// identity, and `models: None` keeps the stored catalog.
    pub fn refresh(access: &'a str, refresh: &'a str, models: Option<&'a [&'a str]>) -> Self {
        Self {
            models,
            create: false,
            account: None,
            plan: None,
            ..Self::sign_in(access, refresh, &[])
        }
    }

    pub async fn save(self, pool: &SqlitePool) -> Result<Option<String>, SaveLoginError> {
        let models: Option<Vec<String>> = self
            .models
            .map(|models| models.iter().map(|m| m.to_string()).collect());
        let refresh = CodexRefresh {
            token: self.refresh,
            account_id: self.account,
            plan: self.plan,
            expires_at: chrono::Utc::now().timestamp() + self.expires_in,
            expect_generation: self.expect_generation,
        };
        db::save_managed_provider_login(
            pool,
            &test_credential_key(),
            "codex",
            "Codex",
            CHATGPT_ENDPOINT,
            "openai_resp",
            self.access,
            models.as_deref(),
            self.create,
            refresh,
        )
        .await
    }

    /// Saves a sign-in; returns the managed provider id.
    pub async fn seed(self, pool: &SqlitePool) -> String {
        self.save(pool)
            .await
            .unwrap()
            .expect("a fresh sign-in always creates the row")
    }
}

/// A user-registered provider; returns its id.
pub async fn provider(
    pool: &SqlitePool,
    name: &str,
    base_url: &str,
    wire: &str,
    key: Option<&str>,
) -> String {
    let credential_key = test_credential_key();
    db::insert_custom_provider(pool, &credential_key, name, base_url, wire, key)
        .await
        .unwrap()
}

/// The common user provider: `mine` at api.example.com.
pub async fn user_provider(pool: &SqlitePool, wire: &str, key: &str) -> String {
    provider(pool, "mine", EXAMPLE_URL, wire, Some(key)).await
}

pub async fn user_model(pool: &SqlitePool, provider_id: &str, model_id: &str, label: &str) {
    db::insert_custom_model(pool, provider_id, model_id, label, None)
        .await
        .unwrap();
}

/// A new agent whose `agents.model` is `model`; returns its id.
pub async fn pinned_agent(pool: &SqlitePool, title: &str, model: &str) -> String {
    let agent = crate::common::create_test_agent(pool, title, None).await;
    exec(
        pool,
        "UPDATE agents SET model = ? WHERE id = ?",
        &[model, &agent.id],
    )
    .await;
    agent.id
}

pub async fn agent_model(pool: &SqlitePool, id: &str) -> Option<String> {
    scalar(pool, "SELECT model FROM agents WHERE id = ?", &[id]).await
}

pub async fn pin_skill(pool: &SqlitePool, model: &str) {
    let sql = "INSERT INTO skills (name, description, source_dir, model, created_at, updated_at) \
               VALUES ('pinned-skill', 'desc', 'pinned-skill', ?, 0, 0)";
    exec(pool, sql, &[model]).await;
}

pub async fn codex_auth(pool: &SqlitePool) -> Option<db::CodexAuth> {
    db::get_codex_auth(pool).await.unwrap()
}

pub async fn setting(pool: &SqlitePool, key: &str) -> Option<String> {
    db::get_setting(pool, key).await.unwrap()
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) {
    db::set_setting(pool, key, value).await.unwrap();
}

/// Makes the stored key of `provider_id` undecryptable, as a rotated
/// `SATURN_CREDENTIALS__KEY` would.
pub async fn corrupt_key(pool: &SqlitePool, provider_id: &str) {
    sqlx::query("UPDATE custom_providers SET encrypted_key = ? WHERE id = ?")
        .bind(vec![0u8; 40])
        .bind(provider_id)
        .execute(pool)
        .await
        .unwrap();
}

/// What a login does after saving: overlays its models on the live map.
pub async fn publish_custom_models(state: &AppState) {
    let custom = db::list_custom_model_overrides(&state.pool, &state.credential_key, true)
        .await
        .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
}
