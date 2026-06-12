use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::db::models::*;
use sqlx::SqlitePool;
use tracing::warn;

use super::{new_id, now};

// =============================================================================
// Custom providers / models (end-user-defined OpenAI-compatible providers)
// =============================================================================
//
// End users register hosted OpenAI-compatible providers (OpenCode Zen,
// OpenRouter, …) at runtime via /api/v1/custom-providers. The API key is
// encrypted on the `custom_providers` row (same ChaCha20-Poly1305 scheme as
// the `credentials` table); models are folded into the live override map by
// `list_custom_model_overrides` at startup and on every registry mutation.

/// Insert a custom provider. `api_key` is encrypted before write (NULL if
/// absent). Returns the new provider id.
pub async fn insert_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    let encrypted: Option<Vec<u8>> = api_key.map(|k| encrypt(credential_key, k));
    sqlx::query(
        "INSERT INTO custom_providers (id, display_name, base_url, wire_protocol, encrypted_key, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(display_name)
    .bind(base_url)
    .bind(wire_protocol)
    .bind(encrypted)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(id)
}

/// Update a custom provider's non-secret fields. The key is re-encrypted only
/// when `api_key` is `Some` (so a metadata-only edit doesn't require resending
/// the secret). Returns true if a row was updated.
pub async fn update_custom_provider(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    id: &str,
    display_name: &str,
    base_url: &str,
    wire_protocol: &str,
    api_key: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let result = if let Some(k) = api_key {
        let blob = encrypt(credential_key, k);
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ?, encrypted_key = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(blob)
        .bind(id)
        .execute(pool)
        .await?
    } else {
        sqlx::query(
            "UPDATE custom_providers SET display_name = ?, base_url = ?, wire_protocol = ? WHERE id = ?",
        )
        .bind(display_name)
        .bind(base_url)
        .bind(wire_protocol)
        .bind(id)
        .execute(pool)
        .await?
    };
    Ok(result.rows_affected() > 0)
}

/// Delete a custom provider. Its models cascade (FK `ON DELETE CASCADE`).
pub async fn delete_custom_provider(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM custom_providers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Fetch one custom provider (non-secret columns).
pub async fn get_custom_provider(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<CustomProvider>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at FROM custom_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// List every custom provider with a `has_key` flag (true when an encrypted
/// key is stored). The key bytes never leave the DB layer.
pub async fn list_custom_providers_with_key_status(
    pool: &SqlitePool,
) -> Result<Vec<(CustomProvider, bool)>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, i64, bool)> = sqlx::query_as(
        "SELECT id, display_name, base_url, wire_protocol, created_at, (encrypted_key IS NOT NULL) \
         FROM custom_providers ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, display_name, base_url, wire_protocol, created_at, has_key)| {
                (
                    CustomProvider {
                        id,
                        display_name,
                        base_url,
                        wire_protocol,
                        created_at,
                    },
                    has_key,
                )
            },
        )
        .collect())
}

/// Insert a model under a provider. A duplicate `(provider_id, model_id)`
/// violates the UNIQUE constraint (surfaced as a sqlx error the handler maps
/// to 409). Returns the new model id.
pub async fn insert_custom_model(
    pool: &SqlitePool,
    provider_id: &str,
    model_id: &str,
    display_label: &str,
    tier_hint: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO custom_models (id, provider_id, model_id, display_label, tier_hint, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(provider_id)
    .bind(model_id)
    .bind(display_label)
    .bind(tier_hint)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(id)
}

/// Delete one custom model. Returns true if a row was removed.
pub async fn delete_custom_model(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM custom_models WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// List models under a provider.
pub async fn list_custom_models(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<Vec<CustomModel>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, provider_id, model_id, display_label, tier_hint, created_at \
         FROM custom_models WHERE provider_id = ? ORDER BY created_at",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await
}

/// Load every custom-provider model as a `(genai_name, ModelOverride)` pair to
/// fold into the live override map. `genai_name` is `<wire_protocol>::<model_id>`
/// so genai pins the adapter (never name-inference); the override carries the
/// provider `base_url` (normalized) as the endpoint and the decrypted key as
/// `resolved_key`. Models whose provider has no key, or whose key fails to
/// decrypt, are skipped with a WARN — one bad row never breaks startup, and a
/// keyless custom model never falls through to a BYOK adapter slot.
pub async fn list_custom_model_overrides(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
) -> Result<Vec<(String, crate::config::ModelOverride)>, sqlx::Error> {
    let rows: Vec<(String, String, Option<Vec<u8>>, String)> = sqlx::query_as(
        "SELECT p.wire_protocol, p.base_url, p.encrypted_key, m.model_id \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id",
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for (wire_protocol, base_url, encrypted_key, model_id) in rows {
        let Some(blob) = encrypted_key else {
            warn!(model_id = %model_id, "list_custom_model_overrides: provider has no key — skipping model");
            continue;
        };
        let resolved_key = match decrypt(credential_key, &blob) {
            Ok(k) => k,
            Err(e) => {
                warn!(model_id = %model_id, error = %e, "list_custom_model_overrides: key decrypt failed — skipping model");
                continue;
            }
        };
        out.push((
            format!("{}::{}", wire_protocol, model_id),
            crate::config::ModelOverride {
                endpoint: Some(crate::config::normalize_base_url(&base_url)),
                api_key_env: None,
                byok_provider: None,
                resolved_key: Some(resolved_key),
            },
        ));
    }
    Ok(out)
}

/// List every custom model for `GET /models`: `(group_display_name, has_key,
/// genai_name, label, tier_hint)`. `genai_name` is `<wire_protocol>::<model_id>`
/// — the value an agent's `model` field is set to (custom models dispatch by
/// full genai name; short-alias / tier selection is deferred). `has_key` drives
/// the entry's `dispatchable` flag.
pub async fn list_custom_models_for_discovery(
    pool: &SqlitePool,
) -> Result<Vec<(String, bool, String, String, Option<String>)>, sqlx::Error> {
    let rows: Vec<(String, bool, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT p.display_name, (p.encrypted_key IS NOT NULL), p.wire_protocol, m.model_id, m.display_label, m.tier_hint \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         ORDER BY p.created_at, m.created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(group, has_key, wire, model_id, label, tier_hint)| {
            (
                group,
                has_key,
                format!("{}::{}", wire, model_id),
                label,
                tier_hint,
            )
        })
        .collect())
}
