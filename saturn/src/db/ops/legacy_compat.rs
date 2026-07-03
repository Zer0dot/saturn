use sqlx::SqlitePool;

use super::now;

/// Flips `credential_status` "missing"→"set" on `kind='http'` integrations
/// matching `credential_lookup_name`; returns affected IDs for `IntegrationUpdated`.
/// Display-only: runtime resolves by name regardless; credential may live on a companion watcher/MCP integration.
pub async fn upgrade_http_integrations_for_credential_lookup(
    pool: &SqlitePool,
    credential_name: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let ids: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM integrations
         WHERE kind = 'http'
           AND json_extract(config, '$.credential_lookup_name') = ?
           AND json_extract(config, '$.credential_status') = 'missing'",
    )
    .bind(credential_name)
    .fetch_all(pool)
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ts = now();
    let mut upgraded = Vec::with_capacity(ids.len());
    for (id,) in ids {
        sqlx::query(
            "UPDATE integrations
             SET config = json_set(config, '$.credential_status', 'set'),
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(ts)
        .bind(&id)
        .execute(pool)
        .await?;
        upgraded.push(id);
    }
    Ok(upgraded)
}
