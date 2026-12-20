use crate::db::models::*;
use sqlx::SqlitePool;

use super::integrations::{row_to_integration, INTEGRATION_COLUMNS};
use super::now;

// Integration runtime state: fire/poll/status writes + due queries. CRUD,
// visibility, and attach-pair ops live in the sibling `integrations` module.

/// Persist a credential FK and flip `config.credential_status` "missing" →
/// "set" in one transaction, so readers never see the two out of sync.
pub async fn set_integration_credential(
    pool: &SqlitePool,
    integration_id: &str,
    credential_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;

    let row: Option<(String,)> = sqlx::query_as("SELECT config FROM integrations WHERE id = ?")
        .bind(integration_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((config_str,)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };

    // Best-effort: if config doesn't deserialize, still persist credential_id
    // (the FK is authoritative; config status is informational, re-derivable).
    let patched_config = match serde_json::from_str::<serde_json::Value>(&config_str) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "credential_status".to_string(),
                    serde_json::Value::String("set".to_string()),
                );
            }
            serde_json::to_string(&v).unwrap_or(config_str)
        }
        Err(e) => {
            tracing::warn!(
                integration_id,
                error = %e,
                "Integration config unparseable while setting credential — leaving config as-is"
            );
            config_str
        }
    };

    let ts = now();
    sqlx::query(
        "UPDATE integrations SET credential_id = ?, config = ?, updated_at = ? WHERE id = ?",
    )
    .bind(credential_id)
    .bind(&patched_config)
    .bind(ts)
    .bind(integration_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Set `next_fire_at` for a trigger-kind integration (schedule/watcher).
/// Value is computed by the caller so the DB layer stays cron-agnostic.
pub async fn set_integration_next_fire_at(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
) -> Result<(), sqlx::Error> {
    let ts = now();
    sqlx::query("UPDATE integrations SET next_fire_at = ?, updated_at = ? WHERE id = ?")
        .bind(next_fire_at)
        .bind(ts)
        .bind(integration_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Schedule-only: after a fire, advance last_fire_at and next_fire_at atomically.
pub async fn advance_schedule_fire(
    pool: &SqlitePool,
    integration_id: &str,
    last_fire_at: i64,
    next_fire_at: i64,
) -> Result<(), sqlx::Error> {
    let ts = now();
    sqlx::query(
        "UPDATE integrations SET last_fire_at = ?, next_fire_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(last_fire_at)
    .bind(next_fire_at)
    .bind(ts)
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Webhook-only: writes the URL-as-capability token. Plaintext at rest
/// (protected by `data/` fs perms, like `github_connection.access_token`);
/// never returned in API responses — shown to the agent once, on creation.
pub async fn set_webhook_token(
    pool: &SqlitePool,
    integration_id: &str,
    token: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE integrations SET webhook_token = ?, updated_at = ? WHERE id = ?")
        .bind(token)
        .bind(now())
        .bind(integration_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Webhook receiver lookup: resolves a URL token to its row, restricted to
/// `kind = 'webhook'` as defense-in-depth against a stray token match.
pub async fn get_webhook_integration_by_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE webhook_token = ? AND kind = 'webhook'"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(token)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_integration))
}

/// MCP-only: writes a status transition into `config.status`, optionally
/// stamping `config.last_error`. `Some(None)` clears an existing error.
pub async fn set_mcp_status<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    integration_id: &str,
    status: &str,
    last_error: Option<Option<&str>>,
) -> Result<(), sqlx::Error> {
    let ts = now();
    match last_error {
        Some(err_opt) => {
            sqlx::query(
                "UPDATE integrations \
                 SET config = json_set(config, '$.status', ?, '$.last_error', ?), updated_at = ? \
                 WHERE id = ?",
            )
            .bind(status)
            // sqlx binds Option::None as JSON null when chained through json_set.
            .bind(err_opt)
            .bind(ts)
            .bind(integration_id)
            .execute(executor)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE integrations \
                 SET config = json_set(config, '$.status', ?), updated_at = ? \
                 WHERE id = ?",
            )
            .bind(status)
            .bind(ts)
            .bind(integration_id)
            .execute(executor)
            .await?;
        }
    }
    Ok(())
}

/// Webhook-only: stamp `config.last_received_at` via `json_set` (no round-trip
/// through Rust for a single field).
pub async fn update_webhook_last_received(
    pool: &SqlitePool,
    integration_id: &str,
    received_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.last_received_at', ?), updated_at = ? \
         WHERE id = ?",
    )
    .bind(received_at)
    .bind(now())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Schedule-only: lists schedules whose `next_fire_at` elapsed. Caller filters
/// `enabled=false`; partial index on `next_fire_at IS NOT NULL` keeps this O(due).
pub async fn list_due_schedules(
    pool: &SqlitePool,
    now_secs: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = 'schedule' AND next_fire_at IS NOT NULL AND next_fire_at <= ? \
         ORDER BY next_fire_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(now_secs)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Watcher-only: lists watchers whose `next_fire_at` elapsed; disabled ones are
/// filtered via `json_extract`. Reuses the schedules' column + partial index.
pub async fn list_due_watchers(
    pool: &SqlitePool,
    now_secs: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let blocked = super::credentials::WATCHER_CREDENTIALS_INCOMPLETE;
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = 'watcher' \
           AND next_fire_at IS NOT NULL \
           AND next_fire_at <= ? \
           AND COALESCE(json_extract(config, '$.enabled'), 1) = 1 \
           AND NOT {blocked} \
         ORDER BY next_fire_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(now_secs)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Per-poll diagnostics persisted with watcher state on every outcome, so
/// agents can self-diagnose stalls via `list_watchers` without container logs.
#[derive(Debug, Clone, Default)]
pub struct WatcherPollDiag<'a> {
    /// One of: "fired", "no_fire", "error", "timeout", "skipped_no_target",
    /// "config_error", "credential_error".
    pub outcome: &'a str,
    /// Truncated stdout from the poll command; None when no command ran.
    pub output: Option<&'a str>,
    /// Poll command wall-clock ms; None when no command ran.
    pub duration_ms: Option<i64>,
}

/// A readiness check is not a poll: preserve actual poll/fire times, error
/// history and cursors. Patch only scheduling and the allowlisted skip outcome.
pub async fn defer_watcher_without_poll(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
    outcome: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integrations SET next_fire_at = ?, \
         config = json_set(config, '$.last_poll_outcome', ?, \
             '$.last_poll_output', NULL, '$.last_poll_duration_ms', NULL), \
         updated_at = ? WHERE id = ? AND kind = 'watcher'",
    )
    .bind(next_fire_at)
    .bind(outcome)
    .bind(now())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Watcher-only: writes post-poll state in one atomic UPDATE; `last_fire_at`
/// omitted on no-fire so a never-fired watcher stays NULL. `set_enabled` flips
/// `$.enabled` in the same UPDATE so auto-disable can't race the runtime tick.
pub async fn update_watcher_after_poll(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
    last_fire_at: Option<i64>,
    last_polled_at: i64,
    consecutive_errors: u32,
    last_errors: &serde_json::Value,
    set_enabled: Option<bool>,
    diag: &WatcherPollDiag<'_>,
) -> Result<(), sqlx::Error> {
    let ts = now();
    let last_errors_str = last_errors.to_string();
    // Baked as SQL literal: sqlx binds bool as int 0/1, which json_set stores as
    // JSON int (serde then fails on strict `enabled: bool`); closed-set, no injection.
    let enabled_clause = match set_enabled {
        Some(true) => ", '$.enabled', json('true')",
        Some(false) => ", '$.enabled', json('false')",
        None => "",
    };

    let last_fire_clause = if last_fire_at.is_some() {
        "last_fire_at = ?, "
    } else {
        ""
    };
    let sql = format!(
        "UPDATE integrations SET \
            next_fire_at = ?, \
            {last_fire_clause}\
            config = json_set(config, \
                '$.last_polled_at', ?, \
                '$.consecutive_errors', ?, \
                '$.last_errors', json(?), \
                '$.last_errors_version', 1, \
                '$.last_poll_outcome', ?, \
                '$.last_poll_output', ?, \
                '$.last_poll_duration_ms', ?{enabled_clause}), \
            updated_at = ? \
         WHERE id = ?"
    );

    let mut q = sqlx::query(&sql).bind(next_fire_at);
    if let Some(lfa) = last_fire_at {
        q = q.bind(lfa);
    }
    q = q
        .bind(last_polled_at)
        .bind(consecutive_errors)
        .bind(&last_errors_str)
        .bind(diag.outcome)
        .bind(diag.output)
        .bind(diag.duration_ms)
        .bind(ts)
        .bind(integration_id);
    q.execute(pool).await?;
    Ok(())
}

/// Persists a watcher's http_poll cursor (`$.http_poll.cursor` only). Silent
/// no-op if config lacks `$.http_poll` (json_set won't create the nested path).
pub async fn set_watcher_poll_cursor(
    pool: &SqlitePool,
    integration_id: &str,
    cursor: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE integrations \
         SET config = json_set(config, '$.http_poll.cursor', ?), updated_at = ? \
         WHERE id = ?",
    )
    .bind(cursor)
    .bind(now())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Check inline authorization and patch only the guide under one write lock.
pub(crate) async fn update_pending_mcp_guide(
    pool: &SqlitePool,
    agent_id: &str,
    name: &str,
    url: &str,
    guide: &serde_json::Value,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT i.id FROM integrations i JOIN agent_integrations ai ON ai.integration_id = i.id
         WHERE i.kind = 'mcp' AND i.title = ? AND ai.agent_id = ?
           AND json_type(i.config, '$.common_install') IS NULL LIMIT 2",
    )
    .bind(name)
    .bind(agent_id)
    .fetch_all(&mut *tx)
    .await?;
    let [id] = ids.as_slice() else {
        return Ok(None);
    };
    if !crate::mcp::remote::waiters::inline_agent_can_authorize(&mut *tx, id, agent_id, url).await?
    {
        return Ok(None);
    }
    sqlx::query(
        "UPDATE integrations SET config = json_set(config, '$.oauth_guide', json(?)),
         updated_at = ? WHERE id = ?",
    )
    .bind(guide.to_string())
    .bind(now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id.clone()))
}
