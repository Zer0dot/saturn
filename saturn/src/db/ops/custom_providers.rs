use crate::credentials::{decrypt, encrypt, CredentialKey};
use crate::db::models::*;
use sqlx::SqlitePool;
use tracing::warn;

use super::{new_id, now};

// User-registered OpenAI-compatible providers; key encrypted like credentials.
// Models fold into the live override map at startup and on every mutation.

/// Inserts a custom provider; encrypts `api_key`. Returns the new id.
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

/// Update a custom provider; key rewritten only when `api_key` is `Some` so
/// metadata-only edits don't resend the secret. Returns true if updated.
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

/// List providers with a `has_key` flag; key bytes stay in the DB layer.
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

/// Insert a model under a provider. Duplicate `(provider_id, model_id)`
/// surfaces as a UNIQUE sqlx error (handler maps to 409). Returns the id.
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

/// Loads `(genai_name, ModelOverride)` pairs for the override map;
/// `genai_name` = `<wire_protocol>::<model_id>` pins the genai adapter. Bad
/// rows (no key/undecryptable) skip with a WARN — never fall through to BYOK.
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

/// One custom model as `GET /models` needs it. `provider_id` is the stable
/// DB id used to group rows under the right provider even when two providers
/// share a `group` (display_name) or a name is edited; `genai_name`
/// (`<wire_protocol>::<model_id>`) is what an agent's `model` field is set to.
pub struct CustomModelDiscovery {
    pub provider_id: String,
    pub group: String,
    pub has_key: bool,
    pub genai_name: String,
    pub label: String,
    pub tier_hint: Option<String>,
}

/// Custom models for `GET /models`, ordered by provider then model creation.
/// rowid tiebreakers keep order deterministic — `created_at` is
/// second-precision, and tier heal's fallback pick is order-sensitive.
pub async fn list_custom_models_for_discovery(
    pool: &SqlitePool,
) -> Result<Vec<CustomModelDiscovery>, sqlx::Error> {
    let rows: Vec<(String, String, bool, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT p.id, p.display_name, (p.encrypted_key IS NOT NULL), p.wire_protocol, m.model_id, m.display_label, m.tier_hint \
         FROM custom_models m JOIN custom_providers p ON m.provider_id = p.id \
         ORDER BY p.created_at, p.rowid, m.created_at, m.rowid",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(provider_id, group, has_key, wire, model_id, label, tier_hint)| {
                CustomModelDiscovery {
                    provider_id,
                    group,
                    has_key,
                    genai_name: format!("{}::{}", wire, model_id),
                    label,
                    tier_hint,
                }
            },
        )
        .collect())
}
