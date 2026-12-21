use serde::Deserialize;
use std::collections::HashMap;

use super::get;
use crate::models::{AgentNode, AgentStatus, GraphEdgeData, WorkstreamData};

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
    pub ephemeral_parent_id: Option<String>,
    /// Populated when `status == "errored"`; persisted so late-arriving clients
    /// see the banner without the live `agent.errored` SSE event.
    pub error_message: Option<String>,
    pub avatar_path: Option<String>,
    /// Per-agent model override; absent means the default tier applies.
    pub model: Option<String>,
}

impl From<GraphNodeData> for AgentNode {
    fn from(data: GraphNodeData) -> Self {
        let status = match data.status.as_str() {
            "idle" => AgentStatus::Idle,
            "executing" => AgentStatus::Executing,
            "reconnecting" => AgentStatus::Reconnecting,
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
            model: data.model,
            model_tier: None,
            model_binding_edited: false,
            reasoning_effort: None,
            skill_scout_model: None,
            skill_scout_reasoning_effort: None,
            inbox_count: 0,
            compacting: false,
            compaction_tokens: None,
            interrupted: false,
            error_message: data.error_message,
            avatar_path: data.avatar_path,
            config_loaded: false,
            removal_deadline: None,
        }
    }
}

/// Whether a `/graph` edge survives bootstrap hydration: both endpoints must
/// exist and neither be an ephemeral fork (mirrors the live path, which never
/// creates fork edges — else a refresh shows a stray line to a gone fork).
pub fn keep_bootstrap_edge(nodes: &HashMap<String, AgentNode>, from: &str, to: &str) -> bool {
    let persistent = |id: &str| nodes.get(id).is_some_and(|n| !n.is_ephemeral());
    persistent(from) && persistent(to)
}

/// Deterministic fallback position (no localStorage/viz-server seed) — rings
/// nodes around the origin by id hash so they don't all stack at (0, 0).
pub fn initial_position_for(id: &str) -> (f64, f64) {
    let hash = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
    let radius = 100.0 + (hash % 200) as f64;
    (angle.cos() * radius, angle.sin() * radius)
}

pub async fn fetch_graph(nodes_only: bool) -> Result<GraphResponse, String> {
    let query = if nodes_only { "?nodes_only=true" } else { "" };
    get(format!("graph{query}")).json("fetch_graph").await
}

pub async fn fetch_workstreams() -> Result<Vec<WorkstreamData>, String> {
    get("workstreams").json("fetch_workstreams").await
}

/// Fetch a single agent's full details (includes system_prompt).
pub async fn fetch_agent(id: &str) -> Result<super::AgentResponse, String> {
    get(format!("agents/{id}")).json("fetch_agent").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bootstrap_keeps_only_edges_between_present_persistent_nodes() {
        let nodes: HashMap<String, AgentNode> = [("a", None), ("b", None), ("fork", Some("b"))]
            .into_iter()
            .map(|(id, parent): (&str, Option<&str>)| {
                let node = AgentNode::new(id.into(), id.into(), None, None, parent.map(Into::into));
                (id.to_string(), node)
            })
            .collect();
        // A → fork(of B): the live path skips these; bootstrap must match.
        for (from, to, kept) in [
            ("a", "b", true),
            ("a", "fork", false),
            ("fork", "a", false),
            ("a", "ghost", false),
            ("ghost", "a", false),
        ] {
            assert_eq!(
                keep_bootstrap_edge(&nodes, from, to),
                kept,
                "{from} -> {to}"
            );
        }
    }

    #[test]
    fn node_carries_model_and_avatar_and_older_payloads_omit_them() {
        // The composer's image-capability warning reads `model`; an older
        // Saturn omits it, which must read as "inherits the default tier".
        let legacy = json!({
            "id": "a", "title": "A", "role": null, "status": "idle",
            "workstream": null, "parent_id": null,
        });
        let mut current = legacy.clone();
        current["model"] = json!("deepseek::deepseek-v4-flash");
        current["avatar_path"] = json!("data/uploads/face.png");
        let node = |wire| AgentNode::from(serde_json::from_value::<GraphNodeData>(wire).unwrap());
        let (old, new) = (node(legacy), node(current));
        assert_eq!((old.model, old.avatar_path), (None, None));
        assert_eq!(new.model.as_deref(), Some("deepseek::deepseek-v4-flash"));
        assert_eq!(new.avatar_path.as_deref(), Some("data/uploads/face.png"));
    }
}
