use crate::db::models::*;
use sqlx::SqlitePool;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

// =============================================================================
// Credentials
// =============================================================================

fn row_to_credential(r: CredentialRow) -> Credential {
    Credential {
        id: r.id,
        owner_user_id: r.owner_user_id,
        name: r.name,
        encrypted_value: r.encrypted_value,
        created_at: r.created_at,
    }
}

/// Insert a new credential. Caller is responsible for encrypting `encrypted_value`
/// via `crate::credentials::encrypt` before calling.
///
/// Returns a constraint violation error if `(owner_user_id, name)` already exists.
pub async fn create_credential(
    pool: &SqlitePool,
    owner_user_id: &str,
    name: &str,
    encrypted_value: Vec<u8>,
) -> Result<Credential, sqlx::Error> {
    tracing::debug!(owner_user_id, name, "create_credential");
    let id = new_id();
    let created_at = now();
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(owner_user_id)
    .bind(name)
    .bind(&encrypted_value)
    .bind(created_at)
    .execute(pool)
    .await?;
    Ok(Credential {
        id,
        owner_user_id: owner_user_id.to_string(),
        name: name.to_string(),
        encrypted_value,
        created_at,
    })
}

pub async fn get_credential(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Credential>, sqlx::Error> {
    tracing::debug!(id, "get_credential");
    let row: Option<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_credential))
}

pub async fn get_credential_by_name(
    pool: &SqlitePool,
    owner_user_id: &str,
    name: &str,
) -> Result<Option<Credential>, sqlx::Error> {
    tracing::debug!(owner_user_id, name, "get_credential_by_name");
    let row: Option<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE owner_user_id = ? AND name = ?",
    )
    .bind(owner_user_id)
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_credential))
}

pub async fn list_credentials_for_owner(
    pool: &SqlitePool,
    owner_user_id: &str,
) -> Result<Vec<Credential>, sqlx::Error> {
    tracing::debug!(owner_user_id, "list_credentials_for_owner");
    let rows: Vec<CredentialRow> = sqlx::query_as(
        "SELECT id, owner_user_id, name, encrypted_value, created_at
         FROM credentials WHERE owner_user_id = ? ORDER BY created_at DESC",
    )
    .bind(owner_user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_credential).collect())
}

/// MCP-only: list all stored credential blobs for an MCP integration.
/// Names follow the `mcp:{integration_id}:{env_var_name}` convention written
/// by `handle_callback_response` for `purpose='mcp_credential'`. Returns
/// `Vec<(env_var_name, encrypted_blob)>` for the supervisor to decrypt and
/// inject as the child process's env at spawn time.
///
/// Multi-credential per integration is the reason MCP integrations leave
/// `integrations.credential_id` NULL — the FK column only models one credential
/// per row, but Slack-class servers need both `SLACK_BOT_TOKEN` and
/// `SLACK_TEAM_ID`. The deterministic-naming convention keeps the schema
/// unchanged while supporting N credentials.
pub async fn list_mcp_credentials_for_integration(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Vec<(String, Vec<u8>)>, sqlx::Error> {
    let prefix = format!("mcp:{}:", integration_id);
    let pattern = format!("{}%", prefix);
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT name, encrypted_value FROM credentials WHERE name LIKE ?")
            .bind(pattern)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(name, blob)| {
            // Strip the `mcp:{integration_id}:` prefix to recover the env var name.
            let env_var = name.strip_prefix(&prefix).unwrap_or(&name).to_string();
            (env_var, blob)
        })
        .collect())
}

/// Fetch an encrypted credential blob by exact `name`, owner-agnostic
/// over user-owned rows. System-scoped rows (BYOK provider keys, owned by
/// `SYSTEM_USER_ID`) are explicitly excluded so an integration whose
/// `credential_lookup_name` happens to collide with a provider name
/// (`anthropic`, `openai`, …) can't accidentally pick up the system key.
/// BYOK keys are loaded only through `get_system_provider_keys`.
///
/// The watcher runtime calls this at poll time to decrypt referenced
/// credentials (it has no acting user; access is gated upstream by the
/// `create_watcher` validation that the source integration is attached
/// to the calling agent). Mirrors the pattern used by
/// `list_mcp_credentials_for_integration` (same owner-agnostic lookup).
pub async fn get_encrypted_credential_by_name(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE name = ? AND owner_user_id != ?",
    )
    .bind(name)
    .bind(SYSTEM_USER_ID)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(blob,)| blob))
}

/// Fetch an encrypted credential blob by stable `id`, excluding
/// system-scoped rows (BYOK provider keys) for the same reason as
/// [`get_encrypted_credential_by_name`]. The watcher runtime and the
/// HTTP-integration request path call this to resolve a credential by its
/// FK / `source_credential_id` before falling back to name lookup.
pub async fn get_encrypted_credential_by_id(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE id = ? AND owner_user_id != ?",
    )
    .bind(id)
    .bind(SYSTEM_USER_ID)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(blob,)| blob))
}

/// Resolve a credential's stable `id` from its `name`, owner-agnostic over
/// user-owned rows (system-scoped BYOK rows excluded, mirroring
/// [`get_encrypted_credential_by_name`]). Used to migrate name-based links
/// to id-based ones (the startup reconcile) and to translate a legacy
/// `source_credential_name` / `credential_lookup_name` into the id the
/// refcount + reap paths operate on.
pub async fn get_credential_id_by_name(
    pool: &SqlitePool,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT id FROM credentials WHERE name = ? AND owner_user_id != ?")
            .bind(name)
            .bind(SYSTEM_USER_ID)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(id,)| id))
}

/// Watcher-only: count `purpose='watcher_credential'` callbacks for an
/// integration that are still `pending`. Mirrors the MCP variant — used
/// by `handle_callback_response` to decide when the last answer should
/// seed the watcher's `next_fire_at` so the runtime starts polling.
pub async fn count_pending_watcher_credential_callbacks(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM callbacks \
         WHERE purpose = 'watcher_credential' AND purpose_ref = ? AND status = 'pending'",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// MCP-only: count `purpose='mcp_credential'` callbacks for an integration
/// that are still `pending`. Used by `handle_callback_response` to decide
/// when the last answer should trigger `supervisor.register()`.
pub async fn count_pending_mcp_credential_callbacks(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM callbacks \
         WHERE purpose = 'mcp_credential' AND purpose_ref = ? AND status = 'pending'",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

/// Delete a credential by id. Returns true if a row was deleted.
pub async fn delete_credential(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    tracing::debug!(id, "delete_credential");
    let result = sqlx::query("DELETE FROM credentials WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Returns true if any integration *other than* `excluding_integration_id`
/// references the credential, either via the `integrations.credential_id` FK
/// or via `HttpIntegrationConfig.credential_lookup_name` matching the
/// credential's `name`.
///
/// `excluding_integration_id` is the integration that was just deleted —
/// callers pass it so the helper doesn't see its own about-to-vanish row.
/// Pass `None` for a generic "is this referenced anywhere?" check.
///
/// Four reference styles are counted, so the refcount is authoritative and
/// reaping a deleted integration's credential can never pull one out from
/// under a still-live integration:
/// - the `integrations.credential_id` FK (single-credential http / watcher),
/// - an http sibling's `credential_lookup_name` matching the credential name,
/// - a watcher's `credential_refs[]` matching by `source_credential_id` (id)
///   or `source_credential_name` (legacy name fallback),
/// - MCP name-ownership: an `mcp:<mcpId>:<var>` credential is live as long as
///   its owning MCP integration (`<mcpId>`) exists — MCP credentials are
///   resolved by name convention, not by FK or ref, so without this branch a
///   watcher reusing an MCP credential would delete it on the watcher's own
///   teardown. The excluded integration is omitted from every branch so the
///   credential of the integration being deleted is seen as unreferenced.
pub async fn credential_is_referenced(
    pool: &SqlitePool,
    credential_id: &str,
    excluding_integration_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let exclude = excluding_integration_id.unwrap_or("");
    let row: (i64,) = sqlx::query_as(
        "SELECT ( \
            EXISTS ( \
                SELECT 1 FROM integrations i \
                JOIN credentials c ON c.id = ?1 \
                WHERE i.id != ?2 \
                  AND ( \
                    i.credential_id = ?1 \
                    OR json_extract(i.config, '$.credential_lookup_name') = c.name \
                    OR EXISTS ( \
                        SELECT 1 FROM json_each(json_extract(i.config, '$.credential_refs')) je \
                        WHERE json_extract(je.value, '$.source_credential_id') = ?1 \
                           OR json_extract(je.value, '$.source_credential_name') = c.name \
                    ) \
                  ) \
            ) \
            OR EXISTS ( \
                SELECT 1 FROM credentials c2 \
                JOIN integrations m ON m.kind = 'mcp' AND m.id != ?2 \
                WHERE c2.id = ?1 AND c2.name LIKE 'mcp:' || m.id || ':%' \
            ) \
         )",
    )
    .bind(credential_id)
    .bind(exclude)
    .fetch_one(pool)
    .await?;
    Ok(row.0 != 0)
}

/// Batch variant of [`get_encrypted_credential_by_id`]: one `id IN (...)`
/// query over user-owned rows (system-scoped BYOK rows excluded for the
/// same reason as the single-row variant), keyed by id. Ids with no row
/// are simply absent from the map; an empty input issues no query. Used
/// by the watcher runtime to resolve all of a poll's credential refs in
/// one round trip instead of one query per ref.
pub async fn get_encrypted_credentials_by_ids(
    pool: &SqlitePool,
    ids: &[&str],
) -> Result<std::collections::HashMap<String, Vec<u8>>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT id, encrypted_value FROM credentials \
         WHERE id IN ({placeholders}) AND owner_user_id != ?"
    );
    let mut q = sqlx::query_as::<_, (String, Vec<u8>)>(&sql);
    for id in ids {
        q = q.bind(*id);
    }
    let rows = q.bind(SYSTEM_USER_ID).fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}
/// Batch variant of [`get_encrypted_credential_by_name`]: one `name IN (...)`
/// query, keyed by name, with the same system-row exclusion. Names are
/// unique per owner but not globally (`UNIQUE(owner_user_id, name)`); like
/// the single-row variant's `fetch_optional`, the first returned row wins
/// when two users share a name. Empty input issues no query.
pub async fn get_encrypted_credentials_by_names(
    pool: &SqlitePool,
    names: &[&str],
) -> Result<std::collections::HashMap<String, Vec<u8>>, sqlx::Error> {
    if names.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = vec!["?"; names.len()].join(",");
    let sql = format!(
        "SELECT name, encrypted_value FROM credentials \
         WHERE name IN ({placeholders}) AND owner_user_id != ?"
    );
    let mut q = sqlx::query_as::<_, (String, Vec<u8>)>(&sql);
    for name in names {
        q = q.bind(*name);
    }
    let rows = q.bind(SYSTEM_USER_ID).fetch_all(pool).await?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for (name, blob) in rows {
        map.entry(name).or_insert(blob);
    }
    Ok(map)
}
