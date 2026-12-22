use sqlx::SqlitePool;
use tracing::warn;

use super::system_credentials::{
    delete_system_credential, system_credentials, upsert_system_credential,
};

use crate::credentials::{decrypt, CredentialKey};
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
    for (name, blob) in system_credentials(pool, WEB_SEARCH_CRED_PREFIX).await? {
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
    upsert_system_credential(pool, credential_key, &name, plaintext).await?;
    // Log the provider name only — never the plaintext value.
    tracing::debug!(provider = %name, "upsert_system_web_search_key");
    Ok(())
}

/// Delete a web-search key; `true` if a row was removed.
pub async fn delete_system_web_search_key(
    pool: &SqlitePool,
    provider: SearchProvider,
) -> Result<bool, sqlx::Error> {
    delete_system_credential(pool, &cred_name(provider)).await
}
