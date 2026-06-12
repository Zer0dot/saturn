use sqlx::SqlitePool;

use super::now;

/// Flip `config.credential_status` from `"missing"` to `"set"` on every
/// `kind = 'http'` integration whose `config.credential_lookup_name` matches
/// `credential_name`. Returns the affected integration IDs so the caller can
/// emit `IntegrationUpdated` for each.
///
/// Called from `handle_callback_response` after a watcher / MCP credential
/// lands, to cover the catalog-install case where the credential is stored
/// against the watcher (or MCP) integration but a companion HTTP integration
/// references it by name. Without this, the HTTP integration's
/// `credential_status` stays "missing" forever even though the runtime
/// successfully resolves the credential by name on every request.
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
