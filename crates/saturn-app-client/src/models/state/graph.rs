use std::collections::{hash_map, HashMap};

use serde::{Deserialize, Serialize};

use crate::models::{is_local, AgentNode, AgentStatus, Edge};

pub type EdgeKey = (String, String);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphState {
    pub nodes: HashMap<String, AgentNode>,
    pub edges: HashMap<EdgeKey, Edge>,
}

/// What a `/graph` read did to the live nodes.
#[derive(Debug, Default, PartialEq)]
pub struct Reconciled {
    /// Agents the server no longer has, still to remove; `true` for forks.
    pub gone: HashMap<String, bool>,
    pub added: bool,
    /// A live agent kept the fields of an event, so its others may be stale.
    pub outrun: bool,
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
    /// and resurrect on restore).
    pub fn remove_node(&mut self, id: &str) {
        self.nodes.remove(id);
        self.edges.retain(|(from, to), _| from != id && to != id);
    }

    /// Grey out a terminated node, leave its workstream and arm its linger
    /// sweep at `deadline` (epoch ms); no-op on a missing node.
    pub fn mark_terminated(&mut self, id: &str, deadline: f64) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.status = AgentStatus::Terminated;
            node.removal_deadline = Some(deadline);
            node.clear_compaction();
            node.workstream = None;
        }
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

    /// Folds a `/graph` read into live state. Events already changed the
    /// `touched` agents since the read began.
    pub fn reconcile(
        &mut self,
        nodes: Vec<AgentNode>,
        touched: &HashMap<String, u64>,
    ) -> Reconciled {
        let live = |node: &AgentNode| node.status != AgentStatus::Terminated;
        let settled = |node: &&AgentNode| {
            live(node) && !is_local(&node.id) && !touched.contains_key(&node.id)
        };
        let held = self.nodes.values().filter(settled);
        let mut result = Reconciled {
            gone: held.map(|n| (n.id.clone(), n.is_ephemeral())).collect(),
            ..Default::default()
        };
        let mut spawned = Vec::new();
        for node in nodes {
            result.gone.remove(&node.id);
            if touched.contains_key(&node.id) {
                result.outrun |= self.nodes.get(&node.id).is_some_and(live);
                continue;
            }
            match self.nodes.entry(node.id.clone()) {
                hash_map::Entry::Occupied(mut held) => held.get_mut().refresh(node),
                hash_map::Entry::Vacant(slot) => {
                    if !node.is_ephemeral() {
                        let parent = node.parent_id.clone();
                        spawned.extend(parent.map(|parent| (parent, node.id.clone())));
                    }
                    slot.insert(node);
                    result.added = true;
                }
            }
        }
        for (parent, id) in spawned {
            if self.nodes.contains_key(&parent) {
                self.ensure_edge(parent, id).is_spawn = true;
            }
        }
        result
    }

    /// Adds `/graph` message edges without overwriting live traffic.
    pub fn merge_edges(&mut self, edges: Vec<Edge>) {
        let mut rows: HashMap<EdgeKey, Edge> = HashMap::new();
        for edge in edges {
            // Pending fork asks follow a pair's messages as a second row.
            let asks = edge.pending_callback_count;
            rows.entry((edge.from.clone(), edge.to.clone()))
                .and_modify(|row| row.pending_callback_count += asks)
                .or_insert(edge);
        }
        for edge in rows.into_values() {
            let held = self.ensure_edge(edge.from.clone(), edge.to.clone());
            if held.message_count == 0 {
                *held = Edge {
                    is_spawn: held.is_spawn,
                    pending_callbacks: std::mem::take(&mut held.pending_callbacks),
                    ..edge
                };
            }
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
    fn remove_node_prunes_its_edges() {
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
        g.remove_node("ghost");
        assert_eq!(g.edges.len(), 3);
        g.remove_node("a");
        // Both directions pruned — leaked entries resurrect on restore.
        assert!(!g.nodes.contains_key("a"));
        assert_eq!(
            g.edges.keys().collect::<Vec<_>>(),
            [&("b".into(), "b".into())]
        );
    }

    #[test]
    fn reconcile_overwrites_server_fields_and_keeps_client_ones() {
        let mut g = graph([
            AgentNode {
                removal_deadline: Some(1.0),
                interrupted: true,
                config_loaded: true,
                model_tier: Some("cheap".into()),
                error_message: Some("old".into()),
                ..node("a", Terminated)
            },
            AgentNode {
                error_message: Some("rate limited".into()),
                interrupted: true,
                ..node("err", Errored)
            },
        ]);
        let errored = AgentNode {
            error_message: Some("no provider key".into()),
            ..node("err", Errored)
        };
        let server = AgentNode {
            title: "Renamed".into(),
            role: Some("role".into()),
            workstream: Some("ws".into()),
            parent_id: Some("err".into()),
            model: Some("m".into()),
            avatar_path: Some("p.png".into()),
            ..node("a", Executing)
        };
        let result = g.reconcile(vec![server.clone(), errored], &Default::default());
        assert_eq!(result, Reconciled::default());
        // A new turn ends the interrupted mark.
        let want = AgentNode {
            config_loaded: true,
            model_tier: Some("cheap".into()),
            ..server
        };
        assert_eq!(g.nodes["a"], want);
        assert_eq!(
            g.nodes["err"].error_message.as_deref(),
            Some("no provider key")
        );
        g.reconcile(
            vec![node("a", Idle), node("err", Idle)],
            &Default::default(),
        );
        let want = AgentNode {
            interrupted: true,
            ..node("err", Idle)
        };
        assert_eq!(g.nodes["err"], want);
    }

    #[test]
    fn reconcile_keeps_an_unsaved_model_pick() {
        // Saving writes an edited binding: `None` here would clear the tier.
        let edited = AgentNode {
            model: Some("picked".into()),
            model_binding_edited: true,
            ..node("a", Idle)
        };
        let mut g = graph([edited.clone()]);
        let renamed = AgentNode {
            title: "Renamed".into(),
            ..node("a", Idle)
        };
        g.reconcile(vec![renamed], &Default::default());
        let want = AgentNode {
            title: "Renamed".into(),
            ..edited
        };
        assert_eq!(g.nodes["a"], want);
    }

    #[test]
    fn reconcile_adds_missing_agents_and_reports_vanished_ones() {
        let mut g = graph([
            node("p", Idle),
            node("local-1", Idle),
            node("lingering", Terminated),
            node("lost", Idle),
            fork("lost-fork", "p", Executing),
        ]);
        let missing = || {
            vec![
                node("p", Idle),
                spawned("child", "p"),
                AgentNode {
                    parent_id: Some("p".into()),
                    ..fork("fork", "p", Executing)
                },
                spawned("orphan", "ghost"),
            ]
        };
        let result = g.reconcile(missing(), &Default::default());
        let lost = [("lost".to_string(), false), ("lost-fork".to_string(), true)];
        let want = Reconciled {
            gone: lost.into(),
            added: true,
            outrun: false,
        };
        assert_eq!(result, want);
        assert_eq!(g.nodes["fork"].status, Executing);
        // Only a present, persistent child gets a spawn edge.
        let edges: Vec<_> = g.edges.iter().map(|(key, e)| (key, e.is_spawn)).collect();
        assert_eq!(edges, [(&("p".to_string(), "child".to_string()), true)]);
        assert!(g.nodes.contains_key("local-1") && g.nodes.contains_key("lingering"));
    }

    #[test]
    fn events_during_a_graph_read_win_over_its_response() {
        // Executing, spawned and terminated after the server took the snapshot.
        let mut g = graph([
            node("busy", Executing),
            node("new", Idle),
            node("lingering", Terminated),
        ]);
        let held = g.nodes.clone();
        let touched = ["busy", "new", "ended", "lingering"].map(|id| (id.to_string(), 1));
        let mut read = |ids: &[&str]| {
            let nodes = ids.iter().map(|id| node(id, Idle)).collect();
            let result = g.reconcile(nodes, &touched.clone().into());
            assert!(result.gone.is_empty() && !result.added);
            assert_eq!(g.nodes, held);
            result.outrun
        };
        // An event can carry one field while a gap lost another.
        assert!(read(&["busy", "ended", "lingering"]));
        assert!(!read(&["ended", "lingering"]), "a termination is complete");
    }

    #[test]
    fn graph_edges_fill_gaps_but_never_overwrite_live_traffic() {
        let edge = |from: &str, to: &str, message_count| Edge {
            message_count,
            ..Edge::new(from.into(), to.into())
        };
        let mut g = GraphState::default();
        g.ensure_edge("a".into(), "b".into()).message_count = 2;
        let spawn = g.ensure_edge("p".into(), "c".into());
        spawn.is_spawn = true;
        spawn.pending_callbacks.insert("cb".into());
        let asked = Edge {
            pending_callback_count: 1,
            ..edge("x", "y", 0)
        };
        g.merge_edges(vec![
            edge("a", "b", 9),
            edge("p", "c", 5),
            edge("x", "y", 1),
            asked,
        ]);
        let held = |from: &str, to: &str| &g.edges[&(from.to_string(), to.to_string())];
        assert_eq!(held("a", "b").message_count, 2);
        let both = held("x", "y");
        assert_eq!((both.message_count, both.pending_callback_count), (1, 1));
        let spawn = held("p", "c");
        assert!(spawn.is_spawn && spawn.has_pending_callback());
        assert_eq!(spawn.message_count, 5);
    }

    #[test]
    fn mark_terminated_arms_the_sweep_and_clears_the_workstream() {
        let mut g = graph([AgentNode {
            workstream: Some("ws".into()),
            compacting: true,
            compaction_tokens: Some(7),
            ..node("a", Idle)
        }]);
        g.mark_terminated("a", 100.0);
        // A re-termination must push the sweep out, not keep the stale time.
        g.mark_terminated("a", 500.0);
        let want = AgentNode {
            removal_deadline: Some(500.0),
            ..node("a", Terminated)
        };
        assert_eq!(g.nodes["a"], want);
        g.mark_terminated("ghost", 1.0);
        assert_eq!(g.nodes.len(), 1);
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
