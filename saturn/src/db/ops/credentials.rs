use crate::db::models::*;
use sqlx::SqlitePool;

use super::users::SYSTEM_USER_ID;
use super::{new_id, now};

fn row_to_credential(r: CredentialRow) -> Credential {
    Credential {
        id: r.id,
        owner_user_id: r.owner_user_id,
        name: r.name,
        encrypted_value: r.encrypted_value,
        created_at: r.created_at,
    }
}

/// Insert a new credential (caller must encrypt `encrypted_value` via
/// `crate::credentials::encrypt` first). Errors on `(owner_user_id, name)` conflict.
pub async fn create_credential<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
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
    .execute(executor)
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

/// MCP-only: lists credential blobs for an MCP integration, keyed by env var
/// name (from the `mcp:{integration_id}:{env_var_name}` convention). Lets
/// multi-credential integrations (e.g. Slack) skip the single-credential FK.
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
            // Recover the env var name from the mcp:{id}: prefix.
            let env_var = name.strip_prefix(&prefix).unwrap_or(&name).to_string();
            (env_var, blob)
        })
        .collect())
}

/// Fetches an encrypted credential blob by exact `name`, excluding
/// system-scoped rows (BYOK keys) so a colliding `credential_lookup_name`
/// can't pick up a provider key; used by the watcher runtime at poll time.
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

/// Fetches an encrypted credential blob by stable `id`, excluding system-scoped
/// rows (same reason as [`get_encrypted_credential_by_name`]); resolves a
/// credential's FK before falling back to name lookup.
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

/// Resolves a credential's stable `id` from its `name` (system rows excluded,
/// mirroring [`get_encrypted_credential_by_name`]); migrates name-based links
/// to id-based, translating legacy `source_credential_name` refs for refcount/reap.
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

/// Watcher-only: count pending `purpose='watcher_credential'` callbacks for
/// an integration; used to detect the last answer and seed `next_fire_at`.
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

/// MCP-only: count pending `purpose='mcp_credential'` callbacks for an
/// integration; used to detect the last answer and trigger `supervisor.register()`.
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

pub async fn mcp_credentials_ready(
    conn: &mut sqlx::SqliteConnection,
    integration_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM integrations i WHERE i.id = ? AND i.kind = 'mcp' \
         AND NOT EXISTS (SELECT 1 FROM callbacks c WHERE c.purpose = 'mcp_credential' \
           AND c.purpose_ref = i.id AND c.status != 'fulfilled') \
         AND NOT EXISTS (SELECT 1 FROM json_each(i.config, '$.env_var_names') env \
           WHERE NOT EXISTS (SELECT 1 FROM credentials cr \
             WHERE cr.owner_user_id != 'system' AND cr.name = 'mcp:' || i.id || ':' || env.value)) \
         AND (SELECT COUNT(DISTINCT cr.name) FROM credentials cr WHERE cr.owner_user_id != 'system' \
              AND substr(cr.name, 1, length(i.id) + 5) = 'mcp:' || i.id || ':') \
             >= (SELECT COUNT(*) FROM callbacks c WHERE c.purpose = 'mcp_credential' \
                 AND c.purpose_ref = i.id))",
    )
    .bind(integration_id)
    .fetch_one(conn)
    .await
}

// Legacy callback payloads aren't reliable; owned, resolvable refs are.
pub(super) const WATCHER_CREDENTIALS_INCOMPLETE: &str = "( \
    EXISTS (SELECT 1 FROM callbacks c WHERE c.purpose = 'watcher_credential' \
      AND c.purpose_ref = integrations.id AND c.status != 'fulfilled') \
    OR (SELECT COUNT(DISTINCT ref.value ->> 'source_credential_name') \
     FROM json_each(integrations.config, '$.credential_refs') ref \
     WHERE substr(ref.value ->> 'source_credential_name', 1, length(integrations.id) + 9) \
           = 'watcher:' || integrations.id || ':' \
       AND EXISTS (SELECT 1 FROM credentials cr WHERE cr.owner_user_id != 'system' \
           AND (cr.id = ref.value ->> 'source_credential_id' \
                OR cr.name = ref.value ->> 'source_credential_name'))) \
    < MAX(COALESCE(integrations.config ->> 'credential_collection_count', 0), \
          (SELECT COUNT(*) FROM callbacks c \
           WHERE c.purpose = 'watcher_credential' AND c.purpose_ref = integrations.id)))";

pub async fn watcher_has_unaccepted_credentials<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT EXISTS (SELECT 1 FROM integrations WHERE id = ? AND {WATCHER_CREDENTIALS_INCOMPLETE})");
    sqlx::query_scalar(&sql).bind(id).fetch_one(executor).await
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

/// True if another integration still references the credential (FK `credential_id`,
/// http's `credential_lookup_name`, watcher's `credential_refs[]`, or MCP
/// `mcp:<mcpId>:<var>` ownership) — excludes `excluding_integration_id`; prevents reaping.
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

/// Batch variant of [`get_encrypted_credential_by_id`]: one `id IN (...)` query
/// (system rows excluded), keyed by id; missing ids absent from map, empty input
/// issues no query. Used by the watcher runtime to resolve refs in one round trip.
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
/// query, keyed by name (system rows excluded). Names unique per owner but not
/// globally — first row wins on a cross-owner collision. Empty input issues no query.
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
