use sqlx::SqlitePool;
use tracing::warn;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

// BYOK keys live in `user_credentials` under sentinel SYSTEM_USER_ID; `name` =
// `ProviderName::as_str()`; (owner_user_id, name) UNIQUE → one row/provider.

use crate::credentials::{decrypt, encrypt, CredentialKey};

use crate::provider_keys::{ProviderKeys, ProviderName};

/// Load, decrypt, and assemble all system provider keys. Unknown providers
/// and undecryptable rows are WARN-skipped so startup survives stale data.
pub async fn get_system_provider_keys(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<ProviderKeys, sqlx::Error> {
    let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT name, encrypted_value FROM user_credentials WHERE owner_user_id = ?",
    )
    .bind(SYSTEM_USER_ID)
    .fetch_all(pool)
    .await?;

    let mut keys = ProviderKeys::empty();
    for (name, blob) in rows {
        // Web-search keys share this table under their own prefix; not ours.
        if name.starts_with(super::web_search_keys::WEB_SEARCH_CRED_PREFIX) {
            continue;
        }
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

/// Upsert a system provider key; encrypts the given plaintext before writing.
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
    // `created_at` deliberately keeps the original on update so the UI's
    // "set at <time>" doesn't bounce on re-POST.
    sqlx::query(
        "INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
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
    // Log the provider name only — never the plaintext value.
    tracing::debug!(provider = %name, "upsert_system_provider_key");
    Ok(())
}

/// Delete a system provider key; `true` if a row was removed.
pub async fn delete_system_provider_key(
    pool: &SqlitePool,
    provider: ProviderName,
) -> Result<bool, sqlx::Error> {
    let name = provider.as_str();
    let result = sqlx::query("DELETE FROM user_credentials WHERE owner_user_id = ? AND name = ?")
        .bind(SYSTEM_USER_ID)
        .bind(name)
        .execute(pool)
        .await?;
    tracing::debug!(provider = %name, "delete_system_provider_key");
    Ok(result.rows_affected() > 0)
}
