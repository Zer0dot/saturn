use std::collections::HashSet;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub message_count: u32,
    pub last_message_at: Option<f64>,
    pub pending_callbacks: HashSet<String>,
}

impl Edge {
    pub fn new(from: String, to: String) -> Self {
        Self {
            from,
            to,
            message_count: 0,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
        }
    }

    pub fn has_pending_callback(&self) -> bool {
        !self.pending_callbacks.is_empty()
    }

    #[allow(dead_code)]
    pub fn log_thickness(&self) -> f64 {
        1.0 + (1.0 + self.message_count as f64).ln()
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
        }
    }
}
