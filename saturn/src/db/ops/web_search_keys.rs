use sqlx::SqlitePool;
use tracing::warn;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::tools::web_search::types::SearchProvider;

// Web-search keys share `user_credentials` with BYOK LLM keys; the prefix keeps
// the namespaces disjoint (LLM loader skips it, this loader requires it).
pub const WEB_SEARCH_CRED_PREFIX: &str = "web_search.";

fn cred_name(provider: SearchProvider) -> String {
    format!("{}{}", WEB_SEARCH_CRED_PREFIX, provider.as_str())
}

/// One provider's stored row. `present` is true whenever a row exists, even
/// when it won't decrypt — so status can still offer removal of stale rows.
pub struct StoredWebSearchKey {
    pub plaintext: Option<String>,
    pub present: bool,
}

/// Web-search API keys stored in the DB, in `SearchProvider::all()` order.
/// Undecryptable rows are WARN-skipped (plaintext `None`, `present` true).
pub async fn get_system_web_search_keys(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Vec<(SearchProvider, StoredWebSearchKey)>, sqlx::Error> {
    let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT name, encrypted_value FROM user_credentials WHERE owner_user_id = ? AND name LIKE ?",
    )
    .bind(SYSTEM_USER_ID)
    .bind(format!("{}%", WEB_SEARCH_CRED_PREFIX))
    .fetch_all(pool)
    .await?;

    let mut out: Vec<(SearchProvider, StoredWebSearchKey)> = SearchProvider::all()
        .iter()
        .map(|p| {
            (
                *p,
                StoredWebSearchKey {
                    plaintext: None,
                    present: false,
                },
            )
        })
        .collect();
    for (name, blob) in rows {
        // LIKE is case-insensitive and `_` is a wildcard; re-check exactly.
        let Some(suffix) = name.strip_prefix(WEB_SEARCH_CRED_PREFIX) else {
            continue;
        };
        let Ok(provider) = suffix.parse::<SearchProvider>() else {
            warn!(name = %name, "get_system_web_search_keys: unknown provider — skipping");
            continue;
        };
        let Some(slot) = out.iter_mut().find(|(p, _)| *p == provider) else {
            continue;
        };
        slot.1.present = true;
        match decrypt(credential_key, &blob) {
            Ok(plaintext) => slot.1.plaintext = Some(plaintext),
            Err(e) => warn!(
                name = %name,
                error = %e,
                "get_system_web_search_keys: failed to decrypt — skipping"
            ),
        }
    }
    Ok(out)
}

/// Upsert a web-search key; encrypts the given plaintext before writing.
pub async fn upsert_system_web_search_key(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    provider: SearchProvider,
    plaintext: &str,
) -> Result<(), sqlx::Error> {
    let name = cred_name(provider);
    let blob = encrypt(credential_key, plaintext);
    // `created_at` keeps the original on update so "set at" doesn't bounce.
    sqlx::query(
        "INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(owner_user_id, name) DO UPDATE SET encrypted_value = excluded.encrypted_value",
    )
    .bind(new_id())
    .bind(SYSTEM_USER_ID)
    .bind(&name)
    .bind(&blob)
    .bind(now())
    .execute(pool)
    .await?;
    // Log the provider name only — never the plaintext value.
    tracing::debug!(provider = %name, "upsert_system_web_search_key");
    Ok(())
}

/// Delete a web-search key; `true` if a row was removed.
pub async fn delete_system_web_search_key(
    pool: &SqlitePool,
    provider: SearchProvider,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM user_credentials WHERE owner_user_id = ? AND name = ?")
        .bind(SYSTEM_USER_ID)
        .bind(cred_name(provider))
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}
