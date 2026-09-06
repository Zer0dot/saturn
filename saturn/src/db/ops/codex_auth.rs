use crate::credentials::{decrypt, CredentialKey};
use crate::db::models::CodexAuth;
use sqlx::SqlitePool;

use super::now;

// Refresh half of the Codex OAuth credential. The access token lives on the
// managed `custom_providers` row instead, where dispatch already reads it.

/// Row id — `codex_auth` holds one ChatGPT account per canvas.
const ROW_ID: i64 = 1;

/// Non-secret view of the stored credential; `None` when not connected.
pub async fn get_codex_auth(pool: &SqlitePool) -> Result<Option<CodexAuth>, sqlx::Error> {
    sqlx::query_as(
        "SELECT account_id, plan, expires_at, refresh_failed, updated_at FROM codex_auth WHERE id = ?",
    )
    .bind(ROW_ID)
    .fetch_optional(pool)
    .await
}

/// Decrypted refresh token plus the generation it belongs to, read together
/// so a re-login between the two reads can't hand back a mismatched pair.
/// `None` when not connected. An undecryptable blob is unrecoverable
/// (restored snapshot, rotated key), so it flags the credential for re-login
/// rather than reading as a transient miss.
pub async fn get_codex_refresh_state(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row: Option<(Vec<u8>, String)> =
        sqlx::query_as("SELECT encrypted_refresh, generation FROM codex_auth WHERE id = ?")
            .bind(ROW_ID)
            .fetch_optional(pool)
            .await?;
    let Some((blob, generation)) = row else {
        return Ok(None);
    };
    match decrypt(credential_key, &blob) {
        Ok(token) => Ok(Some((token, generation))),
        Err(e) => {
            tracing::warn!(error = %e, "codex refresh token failed to decrypt");
            mark_codex_refresh_failed_for(pool, &generation).await?;
            Ok(None)
        }
    }
}

/// Flag the credential as needing a re-login, but only while `generation` is
/// still the stored one: a rejection of the credential a refresh started with
/// must not latch the row a re-login has since replaced — that account would
/// never be retried. Dispatch keeps failing until the user reconnects.
/// Returns true when the row was actually latched.
pub async fn mark_codex_refresh_failed_for(
    pool: &SqlitePool,
    generation: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE codex_auth SET refresh_failed = 1, updated_at = ? \
         WHERE id = ? AND generation = ?",
    )
    .bind(now())
    .bind(ROW_ID)
    .bind(generation)
    .execute(pool)
    .await?;
    // False when a re-login replaced the row mid-flight: nothing was latched,
    // so callers must not announce an invalidation that never happened.
    Ok(result.rows_affected() > 0)
}
