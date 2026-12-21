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

    /// (live, executing) over non-terminated agents; drives canvas controls
    /// (live==0 disables Stop/Clear-all; both counts label confirm modals).
    pub fn live_executing_counts(&self) -> (u32, u32) {
        let mut live = 0u32;
        let mut executing = 0u32;
        for node in self.nodes.values() {
            if matches!(node.status, AgentStatus::Terminated) {
                continue;
            }
            live += 1;
            if matches!(
                node.status,
                AgentStatus::Executing | AgentStatus::Reconnecting
            ) {
                executing += 1;
            }
        }
        (live, executing)
    }

    /// Restores a terminated node to idle, clearing error/interrupted residue.
    /// Idempotent; callers wait for `agent.restored` SSE instead of flipping
    /// optimistically, so a lost response after server success can't diverge.
    pub fn restore_node(&mut self, id: &str) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.status = AgentStatus::Idle;
            node.error_message = None;
            node.interrupted = false;
            // No compaction event will ever arrive for the terminated turn.
            node.clear_compaction();
            node.removal_deadline = None;
        }
    }

    /// Remove a node and every edge touching it (edges would otherwise leak
    /// and resurrect on restore). Returns its workstream for count cleanup.
    pub fn remove_node(&mut self, id: &str) -> Option<String> {
        let ws = self.nodes.remove(id).and_then(|n| n.workstream);
        self.edges.retain(|(from, to), _| from != id && to != id);
        ws
    }

    /// Grey out a terminated node and arm its linger sweep at `deadline`
    /// (epoch ms). Returns its workstream for count cleanup; no-op on a
    /// missing node.
    pub fn mark_terminated(&mut self, id: &str, deadline: f64) -> Option<String> {
        self.nodes.get_mut(id).and_then(|node| {
            node.status = AgentStatus::Terminated;
            node.removal_deadline = Some(deadline);
            node.clear_compaction();
            node.workstream.take()
        })
    }

    /// Display avatar for a node: its own picture, else the nearest ancestor's
    /// (fork target first, then spawn lineage). `true` = inherited, so
    /// renderers tint it "not the original". Shared by node and card header.
    pub fn avatar_for(&self, id: &str) -> Option<(String, bool)> {
        let mut current = self.nodes.get(id)?;
        // Hop cap: parent_id lineage should be acyclic; don't hang if not.
        for hops in 0..32 {
            if let Some(path) = &current.avatar_path {
                return Some((path.clone(), hops > 0));
            }
            let next = current
                .ephemeral_parent_id
                .as_deref()
                .or(current.parent_id.as_deref())?;
            current = self.nodes.get(next)?;
        }
        None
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

    /// Fade duration (secs) from full opacity down to edge_min_opacity; live
    /// edges (spawn, unprocessed inbox, pending callbacks) stay fully opaque.
    pub edge_fade_duration_secs: f64,
    /// Floor opacity for fully-faded historical edges. At 0.0 they disappear
    /// (legacy TTL); at >0.0 the topology stays discoverable for idle links.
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
            history_batch_size: 50,

            edge_fade_duration_secs: 15.0 * 60.0,
            edge_min_opacity: 0.2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SimState {
    pub running: bool,
    pub params: SimParams,
}

/// Per-frame sim scratch kept out of `SimState` so frames never wake its
/// subscribers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SimCache {
    /// Persistent agents in the force sim; forks live in `ephemeral_ids`.
    pub agent_ids: Vec<String>,
    /// Ephemeral forks, excluded from forces and orbit-positioned.
    pub ephemeral_ids: Vec<String>,
    /// Orbit angle in radians, advanced once per frame by `update_orbits`.
    pub orbit_angle: f64,
}

impl SimCache {
    /// Refreshes agent_ids + ephemeral_ids to match nodes. Cheap path (same
    /// membership) allocates nothing; else rebuilds via ephemeral_parent_id.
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
    use AgentStatus::*;

    fn node(id: &str, status: AgentStatus) -> AgentNode {
        AgentNode {
            status,
            ..AgentNode::new(id.into(), id.into(), None, None, None)
        }
    }

    fn fork(id: &str, parent: &str, status: AgentStatus) -> AgentNode {
        AgentNode {
            ephemeral_parent_id: Some(parent.into()),
            ..node(id, status)
        }
    }

    fn spawned(id: &str, parent: &str) -> AgentNode {
        AgentNode {
            parent_id: Some(parent.into()),
            ..node(id, Idle)
        }
    }

    fn graph(nodes: impl IntoIterator<Item = AgentNode>) -> GraphState {
        GraphState {
            nodes: nodes.into_iter().map(|n| (n.id.clone(), n)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn sync_agent_ids_splits_forks_and_tracks_membership() {
        let mut g = graph([node("a", Idle), fork("f", "a", Idle)]);
        let mut cache = SimCache::default();
        cache.sync_agent_ids(&g.nodes);
        assert_eq!(cache.agent_ids, ["a"]);
        assert_eq!(cache.ephemeral_ids, ["f"]);
        g.nodes.remove("f");
        cache.sync_agent_ids(&g.nodes);
        assert!(cache.ephemeral_ids.is_empty());
    }

    #[test]
    fn live_executing_counts_skip_terminated_and_count_reconnecting() {
        // Forks count toward live (Stop/Clear-all act on them); reconnecting
        // is mid-turn and still occupies a dispatch slot.
        let cases = [
            (vec![], (0, 0)),
            (vec![node("a", Terminated), node("b", Terminated)], (0, 0)),
            (
                vec![
                    node("a", Idle),
                    node("b", Executing),
                    node("c", Executing),
                    node("d", Errored),
                    node("e", Terminated),
                ],
                (4, 2),
            ),
            (
                vec![
                    node("a", Idle),
                    node("b", Executing),
                    node("c", Reconnecting),
                ],
                (3, 2),
            ),
            (
                vec![
                    node("parent", Idle),
                    fork("fork", "parent", Executing),
                    fork("dead-fork", "parent", Terminated),
                ],
                (2, 1),
            ),
        ];
        for (nodes, counts) in cases {
            assert_eq!(graph(nodes).live_executing_counts(), counts);
        }
    }

    #[test]
    fn restore_node_flips_terminated_to_idle_and_clears_residue() {
        // No compaction event arrives for the terminated turn, and a live
        // linger deadline would sweep the revived node.
        let mut g = graph([AgentNode {
            error_message: Some("boom".into()),
            interrupted: true,
            compacting: true,
            compaction_tokens: Some(7),
            removal_deadline: Some(1.0),
            ..node("a", Terminated)
        }]);
        g.restore_node("a");
        g.restore_node("ghost");
        assert_eq!(g.nodes.len(), 1, "a missing id is not inserted");
        assert_eq!(g.nodes["a"], node("a", Idle));
    }

    #[test]
    fn remove_node_prunes_its_edges_and_returns_workstream() {
        let mut g = graph([
            AgentNode {
                workstream: Some("ws".into()),
                ..node("a", Terminated)
            },
            node("b", Idle),
        ]);
        g.ensure_edge("a".into(), "b".into());
        g.ensure_edge("b".into(), "a".into());
        g.ensure_edge("b".into(), "b".into());
        assert_eq!(g.remove_node("ghost"), None);
        assert_eq!(g.edges.len(), 3);
        assert_eq!(g.remove_node("a"), Some("ws".into()));
        // Both directions pruned — leaked entries resurrect on restore.
        assert!(!g.nodes.contains_key("a"));
        assert_eq!(
            g.edges.keys().collect::<Vec<_>>(),
            [&("b".into(), "b".into())]
        );
    }

    #[test]
    fn mark_terminated_arms_the_sweep_and_takes_the_workstream() {
        let mut g = graph([AgentNode {
            workstream: Some("ws".into()),
            compacting: true,
            compaction_tokens: Some(7),
            ..node("a", Idle)
        }]);
        assert_eq!(g.mark_terminated("a", 100.0), Some("ws".into()));
        // A re-termination must push the sweep out, not keep the stale time.
        assert_eq!(g.mark_terminated("a", 500.0), None);
        let want = AgentNode {
            removal_deadline: Some(500.0),
            ..node("a", Terminated)
        };
        assert_eq!(g.nodes["a"], want);
        assert_eq!(g.mark_terminated("ghost", 1.0), None);
    }

    #[test]
    fn avatar_for_walks_fork_then_spawn_lineage() {
        let face = "data/uploads/face.png".to_string();
        let g = graph([
            AgentNode {
                avatar_path: Some(face.clone()),
                ..node("parent", Idle)
            },
            fork("fork", "parent", Idle),
            spawned("child", "parent"),
            spawned("grandchild", "child"),
            AgentNode {
                avatar_path: Some("own.png".into()),
                ..spawned("own", "parent")
            },
            node("bare", Idle),
            fork("orphan", "gone", Idle),
            // A parent_id cycle must end at the hop cap, not hang.
            spawned("x", "y"),
            spawned("y", "x"),
        ]);
        let inherited = Some((face.clone(), true));
        for (id, want) in [
            ("own", Some(("own.png".to_string(), false))),
            ("parent", Some((face, false))),
            ("fork", inherited.clone()),
            ("child", inherited.clone()),
            ("grandchild", inherited),
            ("bare", None),
            ("orphan", None),
            ("ghost", None),
            ("x", None),
        ] {
            assert_eq!(g.avatar_for(id), want, "{id}");
        }
    }
}
