use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::models::{AgentNode, Edge};

pub type EdgeKey = (String, String);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphState {
    pub nodes: HashMap<String, AgentNode>,
    pub edges: HashMap<EdgeKey, Edge>,
}

impl GraphState {
    pub fn agent_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn find_edge_mut(&mut self, from: &str, to: &str) -> Option<&mut Edge> {
        self.edges.get_mut(&(from.to_string(), to.to_string()))
    }

    pub fn ensure_edge(&mut self, from: String, to: String) -> &mut Edge {
        self.edges
            .entry((from, to))
            .or_insert_with_key(|(f, t)| Edge::new(f.clone(), t.clone()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SimParams {
    pub repulsion_strength: f64,
    pub spring_stiffness: f64,
    pub spring_rest_length: f64,
    pub damping: f64,
    pub equilibrium_threshold: f64,
    pub workstream_attraction: f64,

    pub max_velocity: f64,
    pub node_mass: f64,
    pub pinned_mass: f64,
    pub history_batch_size: u32,

    /// Seconds over which a message edge linearly fades from full opacity
    /// down to `edge_min_opacity`. Live edges (spawn, unprocessed inbox,
    /// pending callbacks) ignore this and stay fully opaque.
    pub edge_fade_duration_secs: f64,
    /// Floor opacity for fully-faded historical edges. At 0.0, old edges
    /// disappear entirely (legacy TTL behavior). At > 0.0, the topology is
    /// always discoverable even for long-idle connections.
    pub edge_min_opacity: f64,
}

impl Default for SimParams {
    fn default() -> Self {
        Self {
            repulsion_strength: 500.0,
            spring_stiffness: 0.05,
            spring_rest_length: 200.0,
            damping: 0.5,
            equilibrium_threshold: 0.05,
            workstream_attraction: 0.03,

            max_velocity: 5.0,
            node_mass: 1.0,
            pinned_mass: 50.0,
            history_batch_size: 200,

            edge_fade_duration_secs: 15.0 * 60.0,
            edge_min_opacity: 0.2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SimState {
    pub running: bool,
    pub params: SimParams,
    /// Persistent agents participating in the force sim. Cached across ticks
    /// so the 60Hz rAF loop doesn't reallocate from `nodes.keys()` every
    /// frame. Excludes ephemeral forks (those go in `ephemeral_ids` and are
    /// positioned by the orbit step, not the force model).
    pub agent_ids: Vec<String>,
    /// Ephemeral forks. Excluded from force sim; positioned by
    /// `sim::update_orbits` at fixed radius around their `ephemeral_parent_id`.
    pub ephemeral_ids: Vec<String>,
    /// Monotonically-advancing orbit angle (radians). Incremented once per
    /// frame by `update_orbits`; each fork's render angle adds a per-slot
    /// offset on top.
    pub orbit_angle: f64,
}

impl SimState {
    /// Refresh `agent_ids` + `ephemeral_ids` to match `nodes`. Cheap path
    /// (same membership): no allocation. Otherwise rebuilds both caches.
    /// Ephemerals are recognized by `ephemeral_parent_id.is_some()`.
    pub fn sync_agent_ids(&mut self, nodes: &HashMap<String, AgentNode>) {
        // Cheap-path check: total membership unchanged AND each cached id
        // still has the same ephemeral classification.
        let total = self.agent_ids.len() + self.ephemeral_ids.len();
        let total_in_sync = total == nodes.len()
            && self.agent_ids.iter().all(|id| {
                nodes
                    .get(id)
                    .is_some_and(|n| n.ephemeral_parent_id.is_none())
            })
            && self.ephemeral_ids.iter().all(|id| {
                nodes
                    .get(id)
                    .is_some_and(|n| n.ephemeral_parent_id.is_some())
            });
        if total_in_sync {
            return;
        }
        self.agent_ids.clear();
        self.ephemeral_ids.clear();
        for (id, node) in nodes {
            if node.ephemeral_parent_id.is_some() {
                self.ephemeral_ids.push(id.clone());
            } else {
                self.agent_ids.push(id.clone());
            }
        }
    }
}
