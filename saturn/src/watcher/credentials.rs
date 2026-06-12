//! Credential resolution for watcher polls — the phase between "watcher is
//! due" and "dispatch the poll".

use crate::api::integrations::CredentialRef;
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use tracing::warn;

/// Resolve and decrypt every `credential_refs` entry into `(env_name,
/// plaintext)` pairs, in ref order. Each ref resolves id-first (the stable
/// link), falling back to the legacy name for refs the startup reconcile
/// hasn't backfilled yet. Lookups are batched into at most two queries —
/// one `id IN (...)`, then one `name IN (...)` for the refs whose id
/// missed (or that carry no id) — with per-ref semantics identical to a
/// sequential id-then-name lookup.
///
/// All three failure classes (DB error, missing credential, decrypt
/// failure) abort the whole resolution and return the agent-facing error
/// summary; the caller routes it through a single
/// `handle_error(..., "credential_error", ...)` call.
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

/// Log + format a credential-lookup DB failure into the agent-facing
/// summary string.
fn db_error_summary(integration_id: &str, e: &sqlx::Error) -> String {
    warn!(integration_id = %integration_id, error = %e, "watcher: credential lookup DB error");
    format!("credential lookup db error: {}", e)
}
