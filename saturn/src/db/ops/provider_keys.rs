use sqlx::SqlitePool;
use tracing::warn;

use super::system_credentials::{
    delete_system_credential, system_credentials, upsert_system_credential,
};
use super::web_search_keys::WEB_SEARCH_CRED_PREFIX;
use crate::credentials::{decrypt, CredentialKey};
use crate::provider_keys::{ProviderKeys, ProviderName};

/// Load, decrypt, and assemble all system provider keys. Unknown providers
/// and undecryptable rows are WARN-skipped so startup survives stale data.
pub async fn get_system_provider_keys(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<ProviderKeys, sqlx::Error> {
    let mut keys = ProviderKeys::empty();
    for (name, blob) in system_credentials(pool, "").await? {
        // Web-search keys share this table under their own prefix; not ours.
        if name.starts_with(WEB_SEARCH_CRED_PREFIX) {
            continue;
        }
        let Some(provider) = ProviderName::parse(&name) else {
            warn!(name = %name, "get_system_provider_keys: skipping unknown provider name");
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
    upsert_system_credential(pool, credential_key, provider.as_str(), plaintext).await?;
    // Log the provider name only — never the plaintext value.
    tracing::debug!(provider = %provider.as_str(), "upsert_system_provider_key");
    Ok(())
}

/// Delete a system provider key; `true` if a row was removed.
pub async fn delete_system_provider_key(
    pool: &SqlitePool,
    provider: ProviderName,
) -> Result<bool, sqlx::Error> {
    let removed = delete_system_credential(pool, provider.as_str()).await?;
    tracing::debug!(provider = %provider.as_str(), "delete_system_provider_key");
    Ok(removed)
}
