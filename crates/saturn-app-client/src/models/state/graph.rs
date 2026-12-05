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
    fn sync_agent_ids_splits_forks_and_tracks_membership() {
        let mut nodes = HashMap::new();
        for n in [
            node("a", AgentStatus::Idle),
            fork("f", "a", AgentStatus::Idle),
        ] {
            nodes.insert(n.id.clone(), n);
        }
        let mut cache = SimCache::default();
        cache.sync_agent_ids(&nodes);
        assert_eq!(cache.agent_ids, vec!["a".to_string()]);
        assert_eq!(cache.ephemeral_ids, vec!["f".to_string()]);
        nodes.remove("f");
        cache.sync_agent_ids(&nodes);
        assert!(cache.ephemeral_ids.is_empty());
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
    fn live_executing_counts_treats_reconnecting_as_executing() {
        // Reconnecting is mid-turn: still occupies a dispatch slot.
        let mut g = GraphState::default();
        for n in [
            node("a", AgentStatus::Idle),
            node("b", AgentStatus::Executing),
            node("c", AgentStatus::Reconnecting),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        assert_eq!(g.live_executing_counts(), (3, 2));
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
        // Forks are agents too — Stop/Clear-all act on them, counting toward
        // the live total (unlike the force sim); executing forks bump both.
        let mut g = GraphState::default();
        for n in [
            node("parent", AgentStatus::Idle),
            fork("fork", "parent", AgentStatus::Executing),
            fork("dead-fork", "parent", AgentStatus::Terminated),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        assert_eq!(g.live_executing_counts(), (2, 1));
    }

    #[test]
    fn restore_node_flips_terminated_to_idle_and_clears_residue() {
        let mut g = GraphState::default();
        let mut n = node("a", AgentStatus::Terminated);
        n.error_message = Some("boom".to_string());
        n.interrupted = true;
        // A ring left lit by the terminated turn: no compaction event for it
        // will ever arrive, so restore is the last chance to clear it.
        n.compacting = true;
        n.compaction_tokens = Some(7);
        // Restore must disarm the linger sweep or the revived node vanishes.
        n.removal_deadline = Some(1.0);
        g.nodes.insert(n.id.clone(), n);

        g.restore_node("a");

        let restored = &g.nodes["a"];
        assert_eq!(restored.status, AgentStatus::Idle);
        assert_eq!(restored.error_message, None);
        assert!(!restored.interrupted);
        assert!(!restored.compacting);
        assert_eq!(restored.compaction_tokens, None);
        assert_eq!(restored.removal_deadline, None);
    }

    #[test]
    fn restore_node_unknown_id_is_noop() {
        let mut g = GraphState::default();
        // No node added; restoring a missing id must not panic or insert one.
        g.restore_node("ghost");
        assert!(!g.nodes.contains_key("ghost"));
    }

    #[test]
    fn remove_node_prunes_its_edges_and_returns_workstream() {
        let mut g = GraphState::default();
        let mut n = node("a", AgentStatus::Terminated);
        n.workstream = Some("ws".into());
        g.nodes.insert(n.id.clone(), n);
        g.nodes.insert("b".into(), node("b", AgentStatus::Idle));
        g.ensure_edge("a".into(), "b".into());
        g.ensure_edge("b".into(), "a".into());
        g.ensure_edge("b".into(), "b".into());

        assert_eq!(g.remove_node("a"), Some("ws".into()));

        // Both directions pruned — leaked entries resurrect on restore.
        assert!(!g.nodes.contains_key("a"));
        assert_eq!(g.edges.len(), 1);
        assert!(g.edges.contains_key(&("b".into(), "b".into())));
    }

    #[test]
    fn remove_node_missing_id_is_noop() {
        let mut g = GraphState::default();
        g.ensure_edge("x".into(), "y".into());
        assert_eq!(g.remove_node("ghost"), None);
        assert_eq!(g.edges.len(), 1);
    }

    #[test]
    fn mark_terminated_arms_the_sweep_and_takes_the_workstream() {
        let mut g = GraphState::default();
        let mut n = node("a", AgentStatus::Idle);
        n.workstream = Some("ws".into());
        n.compacting = true;
        n.compaction_tokens = Some(7);
        g.nodes.insert(n.id.clone(), n);

        assert_eq!(g.mark_terminated("a", 99.0), Some("ws".into()));
        let marked = &g.nodes["a"];
        assert_eq!(marked.status, AgentStatus::Terminated);
        assert!(!marked.compacting);
        assert_eq!(marked.compaction_tokens, None);
        assert_eq!(marked.removal_deadline, Some(99.0));
        assert_eq!(marked.workstream, None);
    }

    #[test]
    fn mark_terminated_rearm_overwrites_the_deadline() {
        // A re-termination must push the sweep out, not keep the stale time.
        let mut g = GraphState::default();
        g.nodes.insert("a".into(), node("a", AgentStatus::Idle));
        g.mark_terminated("a", 100.0);
        g.mark_terminated("a", 500.0);
        assert_eq!(g.nodes["a"].removal_deadline, Some(500.0));
        assert_eq!(g.mark_terminated("ghost", 1.0), None);
    }

    fn spawned(id: &str, parent: &str) -> AgentNode {
        AgentNode::new(
            id.to_string(),
            id.to_string(),
            None,
            Some(parent.to_string()),
            None,
        )
    }

    #[test]
    fn avatar_for_own_is_not_inherited_fork_and_children_are() {
        let mut g = GraphState::default();
        let mut parent = node("parent", AgentStatus::Idle);
        parent.avatar_path = Some("data/uploads/face.png".to_string());
        g.nodes.insert(parent.id.clone(), parent);
        g.nodes
            .insert("fork".into(), fork("fork", "parent", AgentStatus::Idle));
        g.nodes.insert("child".into(), spawned("child", "parent"));
        // Grandchild inherits through an avatar-less intermediate.
        g.nodes
            .insert("grandchild".into(), spawned("grandchild", "child"));
        let mut own = spawned("own", "parent");
        own.avatar_path = Some("data/uploads/own.png".to_string());
        g.nodes.insert(own.id.clone(), own);

        let face = "data/uploads/face.png".to_string();
        assert_eq!(
            g.avatar_for("own"),
            Some(("data/uploads/own.png".to_string(), false)),
            "own picture wins over lineage and is untinted"
        );
        assert_eq!(g.avatar_for("parent"), Some((face.clone(), false)));
        assert_eq!(g.avatar_for("fork"), Some((face.clone(), true)));
        assert_eq!(g.avatar_for("child"), Some((face.clone(), true)));
        assert_eq!(g.avatar_for("grandchild"), Some((face, true)));
    }

    #[test]
    fn avatar_for_none_when_unset_missing_or_cyclic() {
        let mut g = GraphState::default();
        g.nodes
            .insert("bare".into(), node("bare", AgentStatus::Idle));
        g.nodes
            .insert("orphan".into(), fork("orphan", "gone", AgentStatus::Idle));
        // parent_id cycle must terminate via the hop cap, not hang.
        g.nodes.insert("a".into(), spawned("a", "b"));
        g.nodes.insert("b".into(), spawned("b", "a"));
        assert_eq!(g.avatar_for("bare"), None);
        assert_eq!(g.avatar_for("orphan"), None, "missing fork target is None");
        assert_eq!(g.avatar_for("ghost"), None);
        assert_eq!(g.avatar_for("a"), None);
    }
}
