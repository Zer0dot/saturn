use serde::Deserialize;

use super::{api_call, api_call_unit, get, post, BASE_URL};

/// Response for `GET /dispatcher/status` and `POST /dispatcher/pause`.
/// `paused_since` is `None` when not paused, `Some(unix_seconds)` otherwise.
#[derive(Debug, Clone, Deserialize)]
pub struct DispatcherStatus {
    pub paused: bool,
    #[serde(default)]
    pub paused_since: Option<u64>,
}

/// Current pause state; bootstrap fires this on every SSE (re)connect to
/// reconcile after disconnect windows.
pub async fn fetch_dispatcher_status() -> Result<DispatcherStatus, String> {
    api_call(
        get(&format!("{BASE_URL}/dispatcher/status")),
        None,
        "fetch_dispatcher_status",
        false,
    )
    .await
}

/// Freeze the dispatcher loop. Idempotent — repeated calls return the existing
/// `paused_since`. `dispatcher.paused` SSE only fires on an actual state flip.
pub async fn pause_dispatcher() -> Result<DispatcherStatus, String> {
    api_call(
        post(&format!("{BASE_URL}/dispatcher/pause")),
        None,
        "pause_dispatcher",
        false,
    )
    .await
}

/// Unfreeze the dispatcher loop. Idempotent; response body is discarded, local
/// state flips on Ok and `dispatcher.resumed` SSE re-asserts it shortly after.
pub async fn resume_dispatcher() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/dispatcher/resume")),
        None,
        "resume_dispatcher",
        false,
    )
    .await
}
