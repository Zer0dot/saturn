use crate::db::models::*;
use sqlx::SqlitePool;

use super::integrations::{row_to_integration, INTEGRATION_COLUMNS};
use super::now;

// =============================================================================
// Integration Runtime-State Operations
//
// Fire/poll/status state writes and due queries used by the dispatcher loop,
// scheduler, watcher runtime, MCP supervisor, and webhook receiver. CRUD,
// visibility, and attach-pair operations live in the sibling `integrations`
// module.
// =============================================================================

/// Persist a credential FK on an integration row and flip the embedded
/// `config.credential_status` from "missing" → "set". Single transaction so
/// readers don't observe an integration with credential_id set but config
/// still saying missing (or vice versa).
///
/// Used by `handle_callback_response` after the user supplies a credential
/// value via `ask_user`.
pub async fn set_integration_credential(
    pool: &SqlitePool,
    integration_id: &str,
    credential_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Read current config JSON so we can patch it.
    let row: Option<(String,)> = sqlx::query_as("SELECT config FROM integrations WHERE id = ?")
        .bind(integration_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((config_str,)) = row else {
        return Err(sqlx::Error::RowNotFound);
    };

    // Best-effort patch: if the config doesn't deserialize, log and persist
    // the credential_id anyway — the FK is the source of truth; config status
    // is informational and can be re-derived.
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
/// The value is computed by the caller (scheduler::compute_next_fire_at
/// for schedules, `now()` for watchers seeding their first poll) so the
/// DB layer stays cron-agnostic.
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

/// Schedule-only: after a fire, advance both timestamps atomically.
/// Called from `scheduler::tick` once the trigger message has been enqueued.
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

/// Webhook-only: write the URL-as-capability token onto an integration row.
/// Called immediately after `create_integration` from `create_inbound_webhook`.
/// Plaintext at rest — same precedent as `github_connection.access_token`,
/// protected by filesystem permissions on `data/`. Never returned in API
/// responses (the token is shown to the agent once, on creation).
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

/// Webhook receiver lookup. Resolves a URL token to its integration row.
/// Restricted to `kind = 'webhook'` so a stray token-shaped string can't
/// resolve a different kind (defense in depth — partial unique index already
/// constrains `webhook_token` writes to webhook rows in practice).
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

/// MCP-only: write a status transition into `config.status`, optionally
/// stamping `config.last_error` when transitioning to an error state.
/// Uses SQLite's `json_set` so we don't round-trip the whole JSON shape.
/// Pass `last_error: Some(None)` to clear an existing error on a clean
/// transition (e.g. error → connected on retry success).
pub async fn set_mcp_status(
    pool: &SqlitePool,
    integration_id: &str,
    status: &str,
    last_error: Option<Option<&str>>,
) -> Result<(), sqlx::Error> {
    let ts = now();
    match last_error {
        // Update both status and last_error (set or clear).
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
            .execute(pool)
            .await?;
        }
        // Status only — leave last_error untouched.
        None => {
            sqlx::query(
                "UPDATE integrations \
                 SET config = json_set(config, '$.status', ?), updated_at = ? \
                 WHERE id = ?",
            )
            .bind(status)
            .bind(ts)
            .bind(integration_id)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

/// Webhook-only: stamp `config.last_received_at` on a webhook integration row.
/// Uses SQLite's `json_set` so we don't have to round-trip the whole JSON to
/// Rust just to update one field.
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

/// Schedule-only: list schedule integrations whose `next_fire_at` has elapsed.
/// Caller filters out `enabled=false` rows in code (kept in JSON config) and
/// resolves the target agent via `agent_integrations`.
///
/// Filters on `kind = 'schedule'` AND `next_fire_at <= now`. The partial index
/// on `next_fire_at IS NOT NULL` keeps this O(due) rather than O(all
/// integrations).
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

/// Watcher-only: list watcher integrations whose `next_fire_at` has elapsed.
/// Filters out disabled watchers at the SQL level via `json_extract` so the
/// runtime tick fn never sees them.
///
/// Reuses the `next_fire_at` column + partial index that schedules use —
/// the column is generic ("when this trigger should next fire"), so
/// watchers piggyback on the same index without growing the schema.
pub async fn list_due_watchers(
    pool: &SqlitePool,
    now_secs: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = 'watcher' \
           AND next_fire_at IS NOT NULL \
           AND next_fire_at <= ? \
           AND COALESCE(json_extract(config, '$.enabled'), 1) = 1 \
         ORDER BY next_fire_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(now_secs)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Watcher-only: write the post-poll state in one atomic UPDATE.
///
/// Touches three top-level columns (`next_fire_at`, `last_fire_at`,
/// `updated_at`) and three JSON config fields (`last_polled_at`,
/// `consecutive_errors`, `last_errors`). `last_fire_at` is only advanced
/// when the poll fired (caller passes `Some(now)`); on no-fire it's
/// omitted from the SET so a never-fired watcher's column stays NULL.
///
/// `last_errors` is the ring buffer of recent stderr entries; passed in
/// fully overwritten (caller manages the bounded-size append).
///
/// `set_enabled: Option<bool>`. When `Some(false)`, the watcher's
/// `enabled` JSON field also flips to false in the same atomic UPDATE —
/// used by the auto-disable-at-20-errors path so the runtime can't pick
/// up the watcher between the UPDATE and a separate disable call.
/// `Some(true)` is allowed but currently unused. `None` leaves `enabled`
/// unchanged.
/// Per-poll diagnostic data persisted alongside the existing watcher state.
/// Captured for every poll outcome (fire / no-fire / error / timeout / skip)
/// so agents calling `list_watchers` can self-diagnose silent-stall cases
/// without needing access to the container logs.
#[derive(Debug, Clone, Default)]
pub struct WatcherPollDiag<'a> {
    /// One of: "fired", "no_fire", "error", "timeout", "skipped_no_target",
    /// "config_error", "credential_error".
    pub outcome: &'a str,
    /// Truncated stdout from the poll command (typically last ~2KB). None
    /// for outcomes where no command was run (skip / config error).
    pub output: Option<&'a str>,
    /// Wall-clock duration of the poll command, milliseconds. None for
    /// outcomes where no command was run.
    pub duration_ms: Option<i64>,
}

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
    // Bake the bool as a SQL literal rather than a binding because
    // sqlx encodes Rust `bool` as integer 0/1, which `json_set` then
    // stores as a JSON integer (`0`/`1`) — and serde deserializes
    // `enabled: bool` as a strict JSON boolean, panicking on the
    // integer. The bool is a closed-set value (no injection risk) so
    // direct interpolation is safe; `json('true')` / `json('false')`
    // forces SQLite to treat the value as a JSON boolean.
    let enabled_clause = match set_enabled {
        Some(true) => ", '$.enabled', json('true')",
        Some(false) => ", '$.enabled', json('false')",
        None => "",
    };

    let sql = if last_fire_at.is_some() {
        format!(
            "UPDATE integrations SET \
                next_fire_at = ?, \
                last_fire_at = ?, \
                config = json_set(config, \
                    '$.last_polled_at', ?, \
                    '$.consecutive_errors', ?, \
                    '$.last_errors', json(?), \
                    '$.last_poll_outcome', ?, \
                    '$.last_poll_output', ?, \
                    '$.last_poll_duration_ms', ?{enabled}), \
                updated_at = ? \
             WHERE id = ?",
            enabled = enabled_clause
        )
    } else {
        format!(
            "UPDATE integrations SET \
                next_fire_at = ?, \
                config = json_set(config, \
                    '$.last_polled_at', ?, \
                    '$.consecutive_errors', ?, \
                    '$.last_errors', json(?), \
                    '$.last_poll_outcome', ?, \
                    '$.last_poll_output', ?, \
                    '$.last_poll_duration_ms', ?{enabled}), \
                updated_at = ? \
             WHERE id = ?",
            enabled = enabled_clause
        )
    };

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

/// Persist the http_poll cursor for a watcher. Uses `json_set` so only the
/// `$.http_poll.cursor` key is touched — the surrounding config (request,
/// post_process, diagnostics) is left intact. No-op-safe on a config without
/// an `$.http_poll` object (json_set silently won't create the nested path),
/// but in practice this is only called for watchers that have one.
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
