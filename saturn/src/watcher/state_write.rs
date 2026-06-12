//! Post-poll state writes — the single DB-write chokepoint for poll
//! outcomes.

use crate::db::{self, SqlitePool};
use tracing::warn;

/// Persist the post-poll watcher state via `db::update_watcher_after_poll`.
/// Every poll outcome (fire, no-fire, error, timeout, skip, config error)
/// funnels through here. A failed write is logged as `warn_msg` — with the
/// integration id and error attached — and never propagated: the poll task
/// has already produced its side effects, so the only remaining recourse is
/// operator visibility.
#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_poll_outcome(
    pool: &SqlitePool,
    integration_id: &str,
    next_fire_at: i64,
    last_fire_at: Option<i64>,
    now_secs: i64,
    consecutive_errors: u32,
    last_errors: &serde_json::Value,
    set_enabled: Option<bool>,
    diag: &db::WatcherPollDiag<'_>,
    warn_msg: &'static str,
) {
    if let Err(e) = db::update_watcher_after_poll(
        pool,
        integration_id,
        next_fire_at,
        last_fire_at,
        now_secs,
        consecutive_errors,
        last_errors,
        set_enabled,
        diag,
    )
    .await
    {
        warn!(
            integration_id = %integration_id,
            error = %e,
            "{}", warn_msg
        );
    }
}

/// Convert a `Vec<String>` to a JSON array of strings. Used by the
/// watcher state-update paths to serialize the `last_errors` ring
/// buffer into the form `update_watcher_after_poll` expects.
pub(super) fn vec_to_json_array(v: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        v.iter()
            .map(|s| serde_json::Value::String(s.clone()))
            .collect(),
    )
}
