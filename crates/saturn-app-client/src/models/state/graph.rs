use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::models::{AgentNode, AgentStatus, Edge};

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

    /// `(live, executing)` over non-terminated agents. `live` is every agent
    /// that isn't terminated; `executing` is the subset currently running a
    /// turn. Drives the canvas-control buttons — `live == 0` disables
    /// Stop-all / Clear-all, and both counts label the confirm modals.
    pub fn live_executing_counts(&self) -> (u32, u32) {
        let mut live = 0u32;
        let mut executing = 0u32;
        for node in self.nodes.values() {
            if matches!(node.status, AgentStatus::Terminated) {
                continue;
            }
            live += 1;
            if matches!(node.status, AgentStatus::Executing) {
                executing += 1;
            }
        }
        (live, executing)
    }

    /// Bring a terminated agent's node back to idle in place, clearing the
    /// errored/interrupted residue. Idempotent; a no-op for an unknown id. This
    /// is the sole local restore mutation — the restore controls don't flip the
    /// node optimistically, they post and let the `agent.restored` SSE land
    /// here, so a lost response after a server-side success can't diverge.
    pub fn restore_node(&mut self, id: &str) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.status = AgentStatus::Idle;
            node.error_message = None;
            node.interrupted = false;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, status: AgentStatus) -> AgentNode {
        let mut n = AgentNode::new(id.to_string(), id.to_string(), None, None, None);
        n.status = status;
        n
    }

    fn fork(id: &str, parent: &str, status: AgentStatus) -> AgentNode {
        let mut n = AgentNode::new(
            id.to_string(),
            id.to_string(),
            None,
            None,
            Some(parent.to_string()),
        );
        n.status = status;
        n
    }

    #[test]
    fn live_executing_counts_excludes_terminated_and_counts_executing() {
        let mut g = GraphState::default();
        for n in [
            node("a", AgentStatus::Idle),
            node("b", AgentStatus::Executing),
            node("c", AgentStatus::Executing),
            node("d", AgentStatus::Errored),
            node("e", AgentStatus::Terminated),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        // a, b, c, d are live (e is terminated); b, c are executing.
        assert_eq!(g.live_executing_counts(), (4, 2));
    }

    #[test]
    fn live_executing_counts_empty_graph_is_zero() {
        assert_eq!(GraphState::default().live_executing_counts(), (0, 0));
    }

    #[test]
    fn live_executing_counts_all_terminated_is_zero() {
        let mut g = GraphState::default();
        for n in [
            node("a", AgentStatus::Terminated),
            node("b", AgentStatus::Terminated),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        assert_eq!(g.live_executing_counts(), (0, 0));
    }

    #[test]
    fn live_executing_counts_includes_ephemeral_forks() {
        // Forks are agents too — Stop-all / Clear-all act on them, so they
        // count toward the live total (unlike the force sim, which excludes
        // them). A live executing fork bumps both tallies.
        let mut g = GraphState::default();
        for n in [
            node("parent", AgentStatus::Idle),
            fork("fork", "parent", AgentStatus::Executing),
            fork("dead-fork", "parent", AgentStatus::Terminated),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        // parent + live fork are live; the executing fork is the 1 executing;
        // terminated fork is skipped.
        assert_eq!(g.live_executing_counts(), (2, 1));
    }

    #[test]
    fn restore_node_flips_terminated_to_idle_and_clears_residue() {
        let mut g = GraphState::default();
        let mut n = node("a", AgentStatus::Terminated);
        n.error_message = Some("boom".to_string());
        n.interrupted = true;
        g.nodes.insert(n.id.clone(), n);

        g.restore_node("a");

        let restored = &g.nodes["a"];
        assert_eq!(restored.status, AgentStatus::Idle);
        assert_eq!(restored.error_message, None);
        assert!(!restored.interrupted);
    }

    #[test]
    fn restore_node_unknown_id_is_noop() {
        let mut g = GraphState::default();
        // No node added; restoring a missing id must not panic or insert one.
        g.restore_node("ghost");
        assert!(!g.nodes.contains_key("ghost"));
    }
}
