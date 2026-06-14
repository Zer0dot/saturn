#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConnectionState {
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
    pub reconnecting: bool,
}

/// Saturn dispatcher pause state. Sourced from `GET /dispatcher/status` on SSE
/// connect and reconciled live by `dispatcher.paused` / `dispatcher.resumed`
/// events. Pause is in-memory-only Saturn-side, so we re-fetch on every SSE
/// reconnect — paused state can flip during our disconnect window.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatcherState {
    pub paused: bool,
    /// Unix seconds. `None` when not paused. Used by the paused banner to
    /// render a live "paused 4m 12s ago" counter.
    pub paused_since: Option<u64>,
}
