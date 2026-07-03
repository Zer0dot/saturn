//! Post-poll state writes — the single DB-write chokepoint for poll
//! outcomes.

use crate::db::{self, SqlitePool};
use tracing::warn;

/// Persists post-poll state via `db::update_watcher_after_poll`. A failed
/// write only logs (via `warn_msg`) — the poll's side effects already happened.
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

/// Serializes the `last_errors` ring buffer into the JSON array shape
/// `update_watcher_after_poll` expects.
pub(super) fn vec_to_json_array(v: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        v.iter()
            .map(|s| serde_json::Value::String(s.clone()))
            .collect(),
    )
}
