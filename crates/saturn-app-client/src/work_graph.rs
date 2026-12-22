//! Client model of the `GET /api/v1/work` wait graph: pure state fed by REST
//! snapshots and SSE removals. Edges are open async obligations, not blocked
//! turns. Refetches go through [`WorkGraph::begin_fetch`] and
//! [`WorkGraph::apply_snapshot`] so a racing response can't resurrect a
//! resolved edge.
//! `callback.fulfilled`/`failed` call [`WorkGraph::remove_callback`];
//! creations, `agent.ask_agent` and terminations refetch.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// One `/work` agent: an endpoint of at least one open wait.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkAgent {
    pub id: String,
    pub name: String,
    pub status: String,
}

/// One open agent→agent callback: `from` waits on `to`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkEdge {
    pub callback_id: String,
    pub from: String,
    pub to: String,
    /// RFC 3339, as served.
    pub created_at: String,
}

/// The `GET /api/v1/work` response body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct WorkSnapshot {
    pub agents: Vec<WorkAgent>,
    pub edges: Vec<WorkEdge>,
}

/// Opaque handle for one in-flight snapshot request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchTicket(u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkGraph {
    agents: BTreeMap<String, WorkAgent>,
    /// Keyed by callback id; several callbacks may join the same pair.
    edges: BTreeMap<String, WorkEdge>,
    fetch: u64,
    pending: Option<Removals>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Removals {
    callbacks: HashSet<String>,
    agents: HashSet<String>,
}

impl WorkGraph {
    pub fn from_snapshot(snapshot: WorkSnapshot) -> Self {
        let mut graph = Self::default();
        graph.replace(snapshot);
        graph
    }

    /// Start a refetch. Only the newest ticket's response is applied.
    pub fn begin_fetch(&mut self) -> FetchTicket {
        self.fetch += 1;
        self.pending = Some(Removals::default());
        FetchTicket(self.fetch)
    }

    pub fn cancel_fetch(&mut self, ticket: FetchTicket) {
        if ticket.0 == self.fetch {
            self.pending = None;
        }
    }

    /// Only the latest outstanding ticket can publish a snapshot.
    pub fn apply_snapshot(&mut self, ticket: FetchTicket, mut snapshot: WorkSnapshot) -> bool {
        if ticket.0 != self.fetch {
            return false;
        }
        let Some(removed) = self.pending.take() else {
            return false;
        };
        snapshot.edges.retain(|edge| {
            !removed.callbacks.contains(&edge.callback_id)
                && !removed.agents.contains(&edge.from)
                && !removed.agents.contains(&edge.to)
        });
        self.replace(snapshot);
        true
    }

    fn replace(&mut self, snapshot: WorkSnapshot) {
        self.edges = snapshot
            .edges
            .into_iter()
            .filter(|edge| edge.from != edge.to)
            .map(|edge| (edge.callback_id.clone(), edge))
            .collect();
        self.agents = snapshot
            .agents
            .into_iter()
            .map(|agent| (agent.id.clone(), agent))
            .collect();
        self.prune_agents();
    }

    /// A callback resolved (fulfilled or failed). Returns whether an edge was removed.
    pub fn remove_callback(&mut self, callback_id: &str) -> bool {
        if let Some(removed) = &mut self.pending {
            removed.callbacks.insert(callback_id.to_owned());
        }
        let removed = self.edges.remove(callback_id).is_some();
        if removed {
            self.prune_agents();
        }
        removed
    }

    /// An agent terminated: drop it and every wait touching it.
    pub fn remove_agent(&mut self, agent_id: &str) -> bool {
        if let Some(removed) = &mut self.pending {
            removed.agents.insert(agent_id.to_owned());
        }
        let before = self.edges.len();
        self.edges
            .retain(|_, edge| edge.from != agent_id && edge.to != agent_id);
        let changed = self.edges.len() != before || self.agents.contains_key(agent_id);
        self.prune_agents();
        changed
    }

    fn prune_agents(&mut self) {
        let live: HashSet<&str> = self
            .edges
            .values()
            .flat_map(|edge| [edge.from.as_str(), edge.to.as_str()])
            .collect();
        self.agents.retain(|id, _| live.contains(id.as_str()));
    }

    pub fn agent(&self, id: &str) -> Option<&WorkAgent> {
        self.agents.get(id)
    }

    /// Raw edges, one per callback, oldest first (ties by callback id).
    pub fn edges(&self) -> Vec<&WorkEdge> {
        let mut edges: Vec<_> = self.edges.values().collect();
        edges.sort_by(|a, b| (&a.created_at, &a.callback_id).cmp(&(&b.created_at, &b.callback_id)));
        edges
    }

    /// Distinct `(from, to)` pairs, sorted. Use for drawing one arrow per pair.
    pub fn pairs(&self) -> Vec<(&str, &str)> {
        self.edges
            .values()
            .map(|edge| (edge.from.as_str(), edge.to.as_str()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The wait group containing `id`: agents connected to it through waits in
    /// either direction (weak component), sorted. Empty when `id` waits on
    /// nothing and nothing waits on it.
    pub fn wait_group(&self, id: &str) -> BTreeSet<String> {
        let mut group = BTreeSet::new();
        if !self.agents.contains_key(id) {
            return group;
        }
        let mut stack = vec![id.to_owned()];
        while let Some(next) = stack.pop() {
            if !group.insert(next.clone()) {
                continue;
            }
            for edge in self.edges.values() {
                if edge.from == next && !group.contains(&edge.to) {
                    stack.push(edge.to.clone());
                } else if edge.to == next && !group.contains(&edge.from) {
                    stack.push(edge.from.clone());
                }
            }
        }
        group
    }
}

/// Tarjan's algorithm, iterative so deep chains can't overflow the wasm stack.
pub(crate) fn strongly_connected<'a>(
    adjacency: &'a BTreeMap<&'a str, BTreeSet<&'a str>>,
) -> Vec<Vec<&'a str>> {
    struct Frame<'a> {
        node: &'a str,
        next: std::collections::btree_set::Iter<'a, &'a str>,
    }
    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    let mut low: BTreeMap<&str, usize> = BTreeMap::new();
    let mut on_stack: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut components = Vec::new();
    let mut counter = 0;
    for &root in adjacency.keys() {
        if index.contains_key(root) {
            continue;
        }
        let mut frames = vec![Frame {
            node: root,
            next: adjacency[root].iter(),
        }];
        index.insert(root, counter);
        low.insert(root, counter);
        counter += 1;
        stack.push(root);
        on_stack.insert(root);
        while let Some(frame) = frames.last_mut() {
            let node = frame.node;
            if let Some(&succ) = frame.next.next() {
                if !index.contains_key(succ) {
                    index.insert(succ, counter);
                    low.insert(succ, counter);
                    counter += 1;
                    stack.push(succ);
                    on_stack.insert(succ);
                    frames.push(Frame {
                        node: succ,
                        next: adjacency[succ].iter(),
                    });
                } else if on_stack.contains(succ) {
                    let low_node = low[node].min(index[succ]);
                    low.insert(node, low_node);
                }
                continue;
            }
            frames.pop();
            if let Some(parent) = frames.last() {
                let low_parent = low[parent.node].min(low[node]);
                low.insert(parent.node, low_parent);
            }
            if low[node] == index[node] {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack.remove(member);
                    component.push(member);
                    if member == node {
                        break;
                    }
                }
                components.push(component);
            }
        }
    }
    components
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(id: &str, from: &str, to: &str) -> WorkEdge {
        WorkEdge {
            callback_id: id.into(),
            from: from.into(),
            to: to.into(),
            created_at: format!("2026-11-16T00:00:{:0>2}Z", id.trim_start_matches('c')),
        }
    }

    fn snapshot(edges: &[(&str, &str, &str)]) -> WorkSnapshot {
        let edges: Vec<_> = edges.iter().map(|(id, f, t)| edge(id, f, t)).collect();
        let ids: BTreeSet<&str> = edges
            .iter()
            .flat_map(|e| [e.from.as_str(), e.to.as_str()])
            .collect();
        WorkSnapshot {
            agents: ids
                .into_iter()
                .map(|id| WorkAgent {
                    id: id.into(),
                    name: id.to_uppercase(),
                    status: "idle".into(),
                })
                .collect(),
            edges,
        }
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn parses_the_served_shape() {
        let json = r#"{"agents":[{"id":"a","name":"A","status":"idle"},{"id":"b","name":"B","status":"executing"}],
            "edges":[{"callback_id":"c1","from":"a","to":"b","created_at":"2026-11-16T17:00:00Z"}]}"#;
        let graph = WorkGraph::from_snapshot(serde_json::from_str(json).unwrap());
        assert_eq!(graph.pairs(), [("a", "b")]);
        assert_eq!(graph.agent("b").unwrap().status, "executing");
    }

    #[test]
    fn strongly_connected_groups_only_rings() {
        type Adjacency<'a> = &'a [(&'a str, &'a [&'a str])];
        let cases: [(Adjacency, &[&[&str]]); 3] = [
            (
                &[("a", &["b"]), ("b", &["c"]), ("c", &[])],
                &[&["a"], &["b"], &["c"]],
            ),
            (
                &[("a", &["b"]), ("b", &["c"]), ("c", &["a"]), ("d", &["a"])],
                &[&["a", "b", "c"], &["d"]],
            ),
            (
                &[
                    ("a", &["b"]),
                    ("b", &["a", "x"]),
                    ("x", &["y"]),
                    ("y", &["x"]),
                ],
                &[&["a", "b"], &["x", "y"]],
            ),
        ];
        for (adjacency, expected) in cases {
            let adjacency: BTreeMap<&str, BTreeSet<&str>> = adjacency
                .iter()
                .map(|(node, succ)| (*node, succ.iter().copied().collect()))
                .collect();
            let got: BTreeSet<BTreeSet<&str>> = strongly_connected(&adjacency)
                .into_iter()
                .map(|component| component.into_iter().collect())
                .collect();
            let want: BTreeSet<BTreeSet<&str>> = expected
                .iter()
                .map(|component| component.iter().copied().collect())
                .collect();
            assert_eq!(got, want, "{adjacency:?}");
        }
    }

    #[test]
    fn self_edges_are_ignored() {
        let graph = WorkGraph::from_snapshot(snapshot(&[("c1", "a", "a")]));
        assert!(graph.pairs().is_empty());
        assert!(graph.agent("a").is_none());
    }

    #[test]
    fn duplicate_pairs_collapse_in_pairs_but_not_edges() {
        let mut graph = WorkGraph::from_snapshot(snapshot(&[("c1", "a", "b"), ("c2", "a", "b")]));
        assert_eq!(graph.edges().len(), 2);
        assert_eq!(graph.pairs(), [("a", "b")]);
        assert!(graph.remove_callback("c1"));
        assert_eq!(graph.pairs(), [("a", "b")], "pair survives while c2 open");
        assert!(graph.remove_callback("c2"));
        assert!(graph.pairs().is_empty());
        assert!(graph.agent("a").is_none(), "orphaned endpoints pruned");
        assert!(!graph.remove_callback("c2"));
    }

    #[test]
    fn termination_drops_the_agents_waits() {
        let mut graph = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "a"),
            ("c3", "c", "a"),
        ]));
        assert!(graph.remove_agent("a"));
        assert!(graph.pairs().is_empty());
        assert!(!graph.remove_agent("a"));
    }

    #[test]
    fn wait_groups_are_weak_components() {
        let graph = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "c", "b"),
            ("c3", "x", "y"),
        ]));
        assert_eq!(graph.wait_group("c"), set(&["a", "b", "c"]));
        assert_eq!(graph.wait_group("y"), set(&["x", "y"]));
        assert!(graph.wait_group("nobody").is_empty());
        let mutual = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "a"),
            ("c3", "x", "y"),
            ("c4", "y", "x"),
            ("c5", "b", "x"),
        ]));
        assert_eq!(mutual.wait_group("a"), set(&["a", "b", "x", "y"]));
    }

    #[test]
    fn edges_are_oldest_first() {
        let graph = WorkGraph::from_snapshot(snapshot(&[("c3", "a", "b"), ("c1", "b", "c")]));
        let ids: Vec<_> = graph
            .edges()
            .iter()
            .map(|e| e.callback_id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c3"]);
    }

    #[test]
    fn a_racing_snapshot_cannot_resurrect_a_resolved_callback() {
        let mut graph = WorkGraph::default();
        let ticket = graph.begin_fetch();
        // SSE resolves c1 while the request is in flight.
        graph.remove_callback("c1");
        assert!(graph.apply_snapshot(ticket, snapshot(&[("c1", "a", "b"), ("c2", "b", "c")])));
        assert_eq!(graph.pairs(), [("b", "c")]);
        assert!(graph.agent("a").is_none());
    }

    #[test]
    fn idle_removals_leave_no_state_before_or_after_a_fetch() {
        let mut graph = WorkGraph::default();
        for finish in [None, Some(false), Some(true)] {
            if let Some(success) = finish {
                let ticket = graph.begin_fetch();
                graph.remove_callback("pending");
                if success {
                    assert!(graph.apply_snapshot(ticket, snapshot(&[])));
                } else {
                    graph.cancel_fetch(ticket);
                }
                assert!(!graph.apply_snapshot(ticket, snapshot(&[("late", "a", "b")])));
            }
            let before = graph.clone();
            assert!(!graph.remove_callback("unseen"));
            assert!(!graph.remove_agent("absent"));
            assert_eq!(graph, before);
        }
    }

    #[test]
    fn stale_cancellation_cannot_revive_terminated_endpoints_or_resolved_waits() {
        let mut graph = WorkGraph::default();
        let old = graph.begin_fetch();
        let current = graph.begin_fetch();
        graph.remove_agent("b");
        graph.remove_callback("c3");
        graph.cancel_fetch(old);
        let racing = snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "c"),
            ("c3", "a", "c"),
            ("c4", "c", "d"),
        ]);
        assert!(graph.apply_snapshot(current, racing));
        assert_eq!(graph.pairs(), [("c", "d")]);
        assert!(graph.agent("b").is_none());
    }

    #[test]
    fn only_the_newest_fetch_applies() {
        let mut graph = WorkGraph::default();
        let old = graph.begin_fetch();
        let new = graph.begin_fetch();
        assert!(graph.apply_snapshot(new, snapshot(&[("c2", "b", "c")])));
        assert!(!graph.apply_snapshot(old, snapshot(&[("c1", "a", "b")])));
        assert_eq!(graph.pairs(), [("b", "c")]);
        // A later fetch starts with a clean resolved set.
        graph.remove_callback("c2");
        let next = graph.begin_fetch();
        assert!(graph.apply_snapshot(next, snapshot(&[("c2", "b", "c")])));
        assert_eq!(graph.pairs(), [("b", "c")]);
    }

    #[test]
    fn long_chains_do_not_overflow() {
        let ids: Vec<String> = (0..5000).map(|i| format!("n{i}")).collect();
        let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (i, id) in ids.iter().enumerate() {
            let next = ids[(i + 1) % ids.len()].as_str();
            adjacency.entry(id).or_default().insert(next);
        }
        assert_eq!(strongly_connected(&adjacency)[0].len(), 5000);
    }
}
