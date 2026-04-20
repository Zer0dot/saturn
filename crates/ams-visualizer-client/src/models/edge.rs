use std::collections::HashSet;

use serde::Deserialize;

/// Message edges fade out after this many seconds since the last message.
/// Spawn edges (`is_spawn = true`) ignore this and persist indefinitely.
/// See `Edge::should_render`.
pub const MESSAGE_EDGE_TTL_SECS: f64 = 15.0 * 60.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub message_count: u32,
    pub last_message_at: Option<f64>,
    pub pending_callbacks: HashSet<String>,
    /// True when this edge represents a parent→child spawn relationship,
    /// set by SSE `agent.spawned` and by bootstrap reconstruction from
    /// `node.parent_id`. Spawn edges persist regardless of message recency
    /// so hierarchical topology stays visible after reloads and idle periods.
    pub is_spawn: bool,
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
        }
    }

    pub fn has_pending_callback(&self) -> bool {
        !self.pending_callbacks.is_empty()
    }

    #[allow(dead_code)]
    pub fn log_thickness(&self) -> f64 {
        1.0 + (1.0 + self.message_count as f64).ln()
    }

    /// Whether this edge should render at `now` (seconds since epoch). Spawn
    /// edges always render. Message edges render only within `ttl_secs` of
    /// their last message. Edges with no messages and no spawn flag don't
    /// render at all (shouldn't exist in practice).
    pub fn should_render(&self, now: f64, ttl_secs: f64) -> bool {
        if self.is_spawn {
            return true;
        }
        match self.last_message_at {
            Some(ts) => now - ts < ttl_secs,
            None => false,
        }
    }
}

/// Shape returned by GET /api/v1/graph
#[derive(Debug, Clone, Deserialize)]
pub struct GraphEdgeData {
    pub from: String,
    pub to: String,
    pub message_count: u32,
    pub last_message_at: Option<f64>,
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
        }
    }
}
