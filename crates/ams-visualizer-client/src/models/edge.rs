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
    /// Messages on this edge still in the recipient's inbox (processed=0).
    /// Sourced from `/graph` on bootstrap. Keeps the edge rendered past TTL
    /// when there's queued work so "there are inbox messages" and "there's a
    /// visible connection" never disagree.
    pub unprocessed_count: u32,
    /// Agent-to-agent callbacks from `from` → `to` with status `pending`.
    /// Sourced from `/graph` on bootstrap. Bypasses TTL like `unprocessed_count`.
    /// User-facing callbacks (`ask_user`) are tracked separately in AskUserState
    /// and not counted here.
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

    /// Whether this edge should render at `now` (seconds since epoch). Spawn
    /// edges always render. Edges with live work (unprocessed inbox messages
    /// or pending callback obligations) also bypass the TTL so the graph
    /// doesn't show agents as disconnected while the inbox panel still lists
    /// queued messages. Otherwise, render only within `ttl_secs` of the last
    /// message.
    pub fn should_render(&self, now: f64, ttl_secs: f64) -> bool {
        if self.is_spawn {
            return true;
        }
        if self.unprocessed_count > 0 || self.pending_callback_count > 0 {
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
