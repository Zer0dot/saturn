use crate::credentials::{decrypt, CredentialKey};
use crate::db::models::CodexAuth;
use sqlx::SqlitePool;

use super::now;

/// Non-secret view of the stored credential; `None` when not connected.
pub async fn get_codex_auth(pool: &SqlitePool) -> Result<Option<CodexAuth>, sqlx::Error> {
    sqlx::query_as(
        "SELECT account_id, plan, expires_at, refresh_failed, updated_at FROM codex_auth WHERE id = 1",
    )
    .fetch_optional(pool)
    .await
}

/// Decrypted refresh token and generation, read together to avoid re-login races.
pub async fn get_codex_refresh_state(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row: Option<(Vec<u8>, String)> =
        sqlx::query_as("SELECT encrypted_refresh, generation FROM codex_auth WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    let Some((blob, generation)) = row else {
        return Ok(None);
    };
    match decrypt(credential_key, &blob) {
        Ok(token) => Ok(Some((token, generation))),
        Err(_) => {
            tracing::warn!("managed provider refresh token failed to decrypt");
            mark_codex_refresh_failed_for(pool, &generation).await?;
            Ok(None)
        }
    }
}

/// Latch a refresh failure only if no newer sign-in replaced the credential.
pub async fn mark_codex_refresh_failed_for(
    pool: &SqlitePool,
    generation: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE codex_auth SET refresh_failed = 1, updated_at = ? \
         WHERE id = 1 AND generation = ?",
    )
    .bind(now())
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}
