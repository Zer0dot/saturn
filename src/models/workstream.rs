use serde::Deserialize;

#[derive(Debug, Clone, PartialEq)]
pub struct WorkstreamInfo {
    pub id: String,
    pub agent_count: u32,
    pub color: String,
}

/// Shape returned by GET /api/v1/workstreams
#[derive(Debug, Clone, Deserialize)]
pub struct WorkstreamData {
    pub id: String,
    pub agent_count: u32,
}
