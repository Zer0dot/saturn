use sqlx::SqlitePool;
use tracing::warn;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

// =============================================================================
// BYOK provider keys (system-scoped credentials)
// =============================================================================
//
// Rows are stored in the same `credentials` table owned by the sentinel
// `SYSTEM_USER_ID` user (seeded by `ensure_system_user`). The `name` column
// is the canonical lowercase `ProviderName::as_str()` (`anthropic`, `openai`,
// …). The `(owner_user_id, name)` UNIQUE pair gives exactly one row per
// provider for the system user — UPSERT replaces in place.

use crate::credentials::{decrypt, encrypt, CredentialKey};

use crate::provider_keys::{ProviderKeys, ProviderName};

/// Load every system-scoped provider-key row, decrypt, and assemble into a
/// fresh `ProviderKeys`. Rows with names that don't map to a known
/// `ProviderName` are skipped with a WARN (forward-compat: a stale row from
/// an old build won't crash startup). Rows whose decryption fails (wrong
/// key, corrupted blob) are skipped with a WARN — caller boots with the
/// surviving keys; operator re-POSTs the bad one through the UI.
pub async fn get_system_provider_keys(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<ProviderKeys, sqlx::Error> {
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT name, encrypted_value FROM credentials WHERE owner_user_id = ?")
            .bind(SYSTEM_USER_ID)
            .fetch_all(pool)
            .await?;

    let mut keys = ProviderKeys::empty();
    for (name, blob) in rows {
        let Some(provider) = ProviderName::parse(&name) else {
            warn!(
                name = %name,
                "get_system_provider_keys: skipping unknown provider name"
            );
            continue;
        };
        match decrypt(credential_key, &blob) {
            Ok(plaintext) => keys.set(provider, plaintext),
            Err(e) => warn!(
                name = %name,
                error = %e,
                "get_system_provider_keys: failed to decrypt — skipping"
            ),
        }
    }
    Ok(keys)
}

/// Insert-or-update a system-scoped provider key. Caller passes plaintext;
/// this fn encrypts before writing. The `(SYSTEM_USER_ID, provider.as_str())`
/// UNIQUE constraint guarantees one row per provider.
pub async fn upsert_system_provider_key(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    provider: ProviderName,
    plaintext: &str,
) -> Result<(), sqlx::Error> {
    let name = provider.as_str();
    let blob = encrypt(credential_key, plaintext);
    let id = new_id();
    let created_at = now();
    // `excluded.encrypted_value` is SQLite's reference to the would-be-
    // inserted row's value during UPSERT. `created_at` deliberately stays
    // the original on update (no `excluded.created_at` on the right) so
    // the UI can surface "set at <time>" without it bouncing on re-POST.
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(owner_user_id, name) DO UPDATE SET encrypted_value = excluded.encrypted_value",
    )
    .bind(&id)
    .bind(SYSTEM_USER_ID)
    .bind(name)
    .bind(&blob)
    .bind(created_at)
    .execute(pool)
    .await?;
    // `tracing::debug!` omits the plaintext value deliberately — the only
    // observable is the provider name.
    tracing::debug!(provider = %name, "upsert_system_provider_key");
    Ok(())
}

/// Delete a system-scoped provider key. Returns `true` if a row was
/// removed, `false` if no row existed.
pub async fn delete_system_provider_key(
    pool: &SqlitePool,
    provider: ProviderName,
) -> Result<bool, sqlx::Error> {
    let name = provider.as_str();
    let result = sqlx::query("DELETE FROM credentials WHERE owner_user_id = ? AND name = ?")
        .bind(SYSTEM_USER_ID)
        .bind(name)
        .execute(pool)
        .await?;
    tracing::debug!(provider = %name, "delete_system_provider_key");
    Ok(result.rows_affected() > 0)
}
