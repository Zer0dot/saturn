use serde::Deserialize;
use std::collections::HashMap;

use super::{api_call, get, BASE_URL};
use crate::models::{AgentNode, AgentStatus, GraphEdgeData, HistoryEntry, WorkstreamData};

#[derive(Debug, Deserialize)]
pub struct GraphResponse {
    pub nodes: Vec<GraphNodeData>,
    pub edges: Vec<GraphEdgeData>,
}

#[derive(Debug, Deserialize)]
pub struct GraphNodeData {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: String,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub ephemeral_parent_id: Option<String>,
    /// Populated when `status == "errored"`. Persisted on the Saturn side so
    /// late-arriving clients see the banner without needing the live
    /// `agent.errored` SSE event.
    #[serde(default)]
    pub error_message: Option<String>,
}

impl From<GraphNodeData> for AgentNode {
    fn from(data: GraphNodeData) -> Self {
        let status = match data.status.as_str() {
            "idle" => AgentStatus::Idle,
            "executing" => AgentStatus::Executing,
            "errored" => AgentStatus::Errored,
            "terminated" => AgentStatus::Terminated,
            _ => AgentStatus::Idle,
        };
        AgentNode {
            id: data.id,
            title: data.title,
            role: data.role,
            status,
            workstream: data.workstream,
            parent_id: data.parent_id,
            ephemeral_parent_id: data.ephemeral_parent_id,
            prompt_addendum: None,
            model: None,
            reasoning_effort: None,
            inbox_count: 0,
            compacting: false,
            interrupted: false,
            error_message: data.error_message,
        }
    }
}

/// Whether a `/graph` edge should survive bootstrap hydration: both endpoints
/// must exist as nodes AND neither may be an ephemeral fork. Mirrors the live
/// `handle_message_sent` invariant (net/sse.rs) — a persistent message edge
/// to/from a fork outlives the fork's ~1s lifetime and, after a refresh, would
/// render as a stray solid line straight to the orbiting fork. The live path
/// never creates such edges; the hydration path must drop them to match.
pub fn keep_bootstrap_edge(nodes: &HashMap<String, AgentNode>, from: &str, to: &str) -> bool {
    let persistent = |id: &str| nodes.get(id).is_some_and(|n| !n.is_ephemeral());
    persistent(from) && persistent(to)
}

/// Deterministic fallback position for a node id. Used when bootstrap or a
/// spawn event doesn't have a better position (no localStorage, no viz-server
/// seed). Produces a ring around the origin scaled by the id hash so nodes
/// don't all stack at (0, 0).
pub fn initial_position_for(id: &str) -> (f64, f64) {
    let hash = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
    let radius = 100.0 + (hash % 200) as f64;
    (angle.cos() * radius, angle.sin() * radius)
}

pub async fn fetch_graph() -> Result<GraphResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/graph")),
        None,
        "fetch_graph",
        false,
    )
    .await
}

pub async fn fetch_workstreams() -> Result<Vec<WorkstreamData>, String> {
    api_call(
        get(&format!("{BASE_URL}/workstreams")),
        None,
        "fetch_workstreams",
        false,
    )
    .await
}

/// Fetch a single agent's full details (includes system_prompt).
pub async fn fetch_agent(id: &str) -> Result<super::AgentResponse, String> {
    api_call(
        get(&format!("{BASE_URL}/agents/{id}")),
        None,
        "fetch_agent",
        false,
    )
    .await
}

pub async fn fetch_history(
    agent_id: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<HistoryEntry>, String> {
    // Always request DESC so `offset` paginates older→older from the most recent entry.
    // Reverse client-side so callers still see ASC (oldest-first) — preserves the
    // chat-rendering contract while fixing the >200-entry truncation bug.
    let mut entries: Vec<HistoryEntry> = api_call(
        get(&format!(
            "{BASE_URL}/agents/{agent_id}/history?limit={limit}&offset={offset}&order=desc"
        )),
        None,
        "fetch_history",
        false,
    )
    .await?;
    entries.reverse();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes_for(entries: &[(&str, Option<&str>)]) -> HashMap<String, AgentNode> {
        entries
            .iter()
            .map(|(id, ephemeral_parent)| {
                (
                    id.to_string(),
                    AgentNode::new(
                        id.to_string(),
                        id.to_string(),
                        None,
                        None,
                        ephemeral_parent.map(str::to_string),
                    ),
                )
            })
            .collect()
    }

    #[test]
    fn keeps_edge_between_two_persistent_nodes() {
        let nodes = nodes_for(&[("a", None), ("b", None)]);
        assert!(keep_bootstrap_edge(&nodes, "a", "b"));
    }

    #[test]
    fn drops_edge_to_ephemeral_fork() {
        // A → fork(of B): the live path skips this; bootstrap must too, else it
        // rehydrates as a stray solid line to the orbiting fork.
        let nodes = nodes_for(&[("a", None), ("fork", Some("b"))]);
        assert!(!keep_bootstrap_edge(&nodes, "a", "fork"));
    }

    #[test]
    fn drops_edge_from_ephemeral_fork() {
        let nodes = nodes_for(&[("fork", Some("b")), ("a", None)]);
        assert!(!keep_bootstrap_edge(&nodes, "fork", "a"));
    }

    #[test]
    fn drops_edge_with_missing_endpoint() {
        let nodes = nodes_for(&[("a", None)]);
        assert!(!keep_bootstrap_edge(&nodes, "a", "ghost"));
        assert!(!keep_bootstrap_edge(&nodes, "ghost", "a"));
    }
}
