use std::collections::HashSet;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub message_count: u32,
    pub last_message_at: Option<f64>,
    pub pending_callbacks: HashSet<String>,
    /// Parent→child spawn edge (agent.spawned or parent_id); persists past TTL.
    pub is_spawn: bool,
    /// Unprocessed inbox count (from `/graph`); edge rendered past TTL while queued.
    pub unprocessed_count: u32,
    /// Pending agent callbacks (from/to); bypasses TTL, excludes `ask_user`.
    pub pending_callback_count: u32,
}

impl Edge {
    pub fn new(from: String, to: String) -> Self {
        Self {
            from,
            to,
            message_count: 0,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
            is_spawn: false,
            unprocessed_count: 0,
            pending_callback_count: 0,
        }
    }

    pub fn has_pending_callback(&self) -> bool {
        !self.pending_callbacks.is_empty()
    }

    #[allow(dead_code)]
    pub fn log_thickness(&self) -> f64 {
        1.0 + (1.0 + self.message_count as f64).ln()
    }

    /// True unless empty (no spawn/messages/queued work); fade lives in `opacity()`.
    pub fn should_render(&self) -> bool {
        self.is_spawn
            || self.message_count > 0
            || self.unprocessed_count > 0
            || self.pending_callback_count > 0
            || self.last_message_at.is_some()
    }

    /// Opacity at `now`: spawn/live edges (unprocessed/pending) stay 1.0; others
    /// fade linearly to `min_opacity` over `fade_duration_secs`, then hold floor.
    pub fn opacity(&self, now: f64, fade_duration_secs: f64, min_opacity: f64) -> f64 {
        if self.is_spawn || self.unprocessed_count > 0 || self.pending_callback_count > 0 {
            return 1.0;
        }
        let Some(ts) = self.last_message_at else {
            return min_opacity;
        };
        if fade_duration_secs <= 0.0 {
            return min_opacity;
        }
        let age = (now - ts).max(0.0);
        let t = (age / fade_duration_secs).clamp(0.0, 1.0);
        1.0 - t * (1.0 - min_opacity)
    }
}

/// Shape returned by GET /api/v1/graph
#[derive(Debug, Clone, Deserialize)]
pub struct GraphEdgeData {
    pub from: String,
    pub to: String,
    pub message_count: u32,
    pub last_message_at: Option<f64>,
    #[serde(default)]
    pub unprocessed_count: u32,
    #[serde(default)]
    pub pending_callback_count: u32,
}

impl From<GraphEdgeData> for Edge {
    fn from(data: GraphEdgeData) -> Self {
        Self {
            from: data.from,
            to: data.to,
            message_count: data.message_count,
            last_message_at: data.last_message_at,
            pending_callbacks: HashSet::new(),
            is_spawn: false,
            unprocessed_count: data.unprocessed_count,
            pending_callback_count: data.pending_callback_count,
        }
    }
}
