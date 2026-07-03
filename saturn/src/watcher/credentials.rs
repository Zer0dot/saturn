//! Credential resolution for watcher polls: between watcher-due and dispatch.

use crate::api::integrations::CredentialRef;
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use tracing::warn;

/// Resolve + decrypt `credential_refs` into `(env_name, plaintext)` pairs.
/// Each ref resolves id-first, falling back to legacy name lookup, batched
/// into at most two queries; any failure aborts with an agent-facing error.
pub(super) async fn resolve_poll_credentials(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    integration_id: &str,
    refs: &[CredentialRef],
) -> Result<Vec<(String, String)>, String> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<&str> = refs
        .iter()
        .filter_map(|r| r.source_credential_id.as_deref())
        .collect();
    let by_id = match db::get_encrypted_credentials_by_ids(pool, &ids).await {
        Ok(m) => m,
        Err(e) => return Err(db_error_summary(integration_id, &e)),
    };
    let fallback_names: Vec<&str> = refs
        .iter()
        .filter(|r| match r.source_credential_id.as_deref() {
            Some(id) => !by_id.contains_key(id),
            None => true,
        })
        .map(|r| r.source_credential_name.as_str())
        .collect();
    let by_name = match db::get_encrypted_credentials_by_names(pool, &fallback_names).await {
        Ok(m) => m,
        Err(e) => return Err(db_error_summary(integration_id, &e)),
    };

    let mut plaintext: Vec<(String, String)> = Vec::with_capacity(refs.len());
    for cref in refs {
        let blob = cref
            .source_credential_id
            .as_deref()
            .and_then(|id| by_id.get(id))
            .or_else(|| by_name.get(cref.source_credential_name.as_str()));
        let Some(blob) = blob else {
            return Err(format!(
                "credential '{}' not found (referenced by env var '{}'). Source \
                 integration may have been deleted; recreate the watcher with current \
                 references.",
                cref.source_credential_name, cref.name
            ));
        };
        match crate::credentials::decrypt(credential_key, blob) {
            Ok(plain) => plaintext.push((cref.name.clone(), plain)),
            Err(e) => {
                return Err(format!(
                    "credential decrypt failed for env var '{}' (source '{}'): {}",
                    cref.name, cref.source_credential_name, e
                ));
            }
        }
    }
    Ok(plaintext)
}

/// Log + format a credential-lookup DB failure into an agent-facing message.
fn db_error_summary(integration_id: &str, e: &sqlx::Error) -> String {
    warn!(integration_id = %integration_id, error = %e, "watcher: credential lookup DB error");
    format!("credential lookup db error: {}", e)
}
