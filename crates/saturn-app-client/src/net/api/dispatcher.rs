use serde::Deserialize;

use super::{get, post};

/// Response for `GET /dispatcher/status` and `POST /dispatcher/pause`.
/// `paused_since` is `None` when not paused, `Some(unix_seconds)` otherwise.
#[derive(Debug, Clone, Deserialize)]
pub struct DispatcherStatus {
    pub paused: bool,
    pub paused_since: Option<u64>,
}

/// Current pause state; bootstrap fires this on every SSE (re)connect to
/// reconcile after disconnect windows.
pub async fn fetch_dispatcher_status() -> Result<DispatcherStatus, String> {
    get("dispatcher/status")
        .json("fetch_dispatcher_status")
        .await
}

/// Freeze the dispatcher loop. Idempotent — repeated calls return the existing
/// `paused_since`. `dispatcher.paused` SSE only fires on an actual state flip.
pub async fn pause_dispatcher() -> Result<DispatcherStatus, String> {
    post("dispatcher/pause").json("pause_dispatcher").await
}

/// Unfreeze the dispatcher loop. Idempotent; response body is discarded, local
/// state flips on Ok and `dispatcher.resumed` SSE re-asserts it shortly after.
pub async fn resume_dispatcher() -> Result<(), String> {
    post("dispatcher/resume").unit("resume_dispatcher").await
}
