use crate::credentials::{decrypt, CredentialKey};
use crate::db::models::CodexAuth;
use sqlx::SqlitePool;

use super::now;

#[derive(Clone, Copy)]
pub(super) enum ManagedAuth {
    Codex,
    Claude,
}

impl ManagedAuth {
    pub(super) fn for_owner(owner: &str) -> Result<Self, sqlx::Error> {
        match owner {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            _ => Err(sqlx::Error::Protocol(
                "unsupported managed provider owner".into(),
            )),
        }
    }

    pub(super) fn table(self) -> &'static str {
        match self {
            Self::Codex => "codex_auth",
            Self::Claude => "claude_auth",
        }
    }
}

/// Non-secret view of the stored credential; `None` when not connected.
pub async fn get_codex_auth(pool: &SqlitePool) -> Result<Option<CodexAuth>, sqlx::Error> {
    get_auth(pool, ManagedAuth::Codex).await
}

/// Non-secret view of the stored credential; `None` when not connected.
pub async fn get_claude_auth(pool: &SqlitePool) -> Result<Option<CodexAuth>, sqlx::Error> {
    get_auth(pool, ManagedAuth::Claude).await
}

async fn get_auth(pool: &SqlitePool, owner: ManagedAuth) -> Result<Option<CodexAuth>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT account_id, plan, expires_at, refresh_failed, updated_at FROM {} WHERE id = 1",
        owner.table()
    ))
    .fetch_optional(pool)
    .await
}

/// Decrypted refresh token and generation, read together to avoid re-login races.
pub async fn get_codex_refresh_state(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Option<(String, String)>, sqlx::Error> {
    get_refresh_state(pool, credential_key, ManagedAuth::Codex).await
}

/// Decrypted refresh token and generation, read together to avoid re-login races.
pub async fn get_claude_refresh_state(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Option<(String, String)>, sqlx::Error> {
    get_refresh_state(pool, credential_key, ManagedAuth::Claude).await
}

async fn get_refresh_state(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    owner: ManagedAuth,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row: Option<(Vec<u8>, String)> = sqlx::query_as(&format!(
        "SELECT encrypted_refresh, generation FROM {} WHERE id = 1",
        owner.table()
    ))
    .fetch_optional(pool)
    .await?;
    let Some((blob, generation)) = row else {
        return Ok(None);
    };
    match decrypt(credential_key, &blob) {
        Ok(token) => Ok(Some((token, generation))),
        Err(_) => {
            tracing::warn!("managed provider refresh token failed to decrypt");
            mark_refresh_failed_for(pool, &generation, owner).await?;
            Ok(None)
        }
    }
}

/// Latch a refresh failure only if no newer sign-in replaced the credential.
pub async fn mark_codex_refresh_failed_for(
    pool: &SqlitePool,
    generation: &str,
) -> Result<bool, sqlx::Error> {
    mark_refresh_failed_for(pool, generation, ManagedAuth::Codex).await
}

/// Latch a refresh failure only if no newer sign-in replaced the credential.
pub async fn mark_claude_refresh_failed_for(
    pool: &SqlitePool,
    generation: &str,
) -> Result<bool, sqlx::Error> {
    mark_refresh_failed_for(pool, generation, ManagedAuth::Claude).await
}

async fn mark_refresh_failed_for(
    pool: &SqlitePool,
    generation: &str,
    owner: ManagedAuth,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(&format!(
        "UPDATE {} SET refresh_failed = 1, updated_at = ? \
         WHERE id = 1 AND generation = ?",
        owner.table()
    ))
    .bind(now())
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}
