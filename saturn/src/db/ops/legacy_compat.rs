use sqlx::SqlitePool;

use super::now;

/// Flips `credential_status` "missing"→"set" on `kind='http'` integrations
/// matching `credential_lookup_name`; returns affected IDs.
/// Display-only: runtime resolves credentials by name regardless.
pub async fn upgrade_http_integrations_for_credential_lookup(
    pool: &SqlitePool,
    credential_name: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "UPDATE integrations
         SET config = json_set(config, '$.credential_status', 'set'),
             updated_at = ?
         WHERE kind = 'http'
           AND json_extract(config, '$.credential_lookup_name') = ?
           AND json_extract(config, '$.credential_status') = 'missing'
         RETURNING id",
    )
    .bind(now())
    .bind(credential_name)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}
