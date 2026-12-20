#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConnectionState {
    pub source: Option<web_sys::EventSource>,
    pub generation: u64,
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
    pub reconnecting: bool,
}

/// Dispatcher pause state: seeded via `GET /dispatcher/status` on SSE connect,
/// updated live by `dispatcher.paused`/`resumed`. Re-fetched each reconnect —
/// pause is Saturn-in-memory-only and can flip during a disconnect.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatcherState {
    pub paused: bool,
    /// Unix seconds; `None` when not paused. Feeds the paused banner's counter.
    pub paused_since: Option<u64>,
}
