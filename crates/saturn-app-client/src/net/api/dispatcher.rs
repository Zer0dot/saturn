use serde::Deserialize;

use super::{api_call, api_call_unit, get, post, BASE_URL};

/// Response shape for `GET /dispatcher/status` and `POST /dispatcher/pause`.
/// `paused_since` is `None` when not paused; `Some(unix_seconds)` otherwise.
/// Saturn doesn't emit `paused_since` on the `/resume` response, which carries
/// just `{ "paused": false }` — see `resume_dispatcher` (returns `()`).
#[derive(Debug, Clone, Deserialize)]
pub struct DispatcherStatus {
    pub paused: bool,
    #[serde(default)]
    pub paused_since: Option<u64>,
}

/// Current pause state. Cheap call; the bootstrap path fires this on every
/// SSE (re)connect so the client reconciles after disconnect windows.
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
/// `paused_since`. Saturn emits `dispatcher.paused` only on actual state flip;
/// callers can update local state from this response without waiting for SSE.
pub async fn pause_dispatcher() -> Result<DispatcherStatus, String> {
    api_call(
        post(&format!("{BASE_URL}/dispatcher/pause")),
        None,
        "pause_dispatcher",
        false,
    )
    .await
}

/// Unfreeze the dispatcher loop. Idempotent. Response is `{ paused: false }`
/// — we discard it; local state flips to `paused = false` on Ok and the SSE
/// `dispatcher.resumed` event re-asserts the same state shortly after.
pub async fn resume_dispatcher() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/dispatcher/resume")),
        None,
        "resume_dispatcher",
        false,
    )
    .await
}
