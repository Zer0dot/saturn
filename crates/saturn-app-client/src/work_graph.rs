//! Client model of the canvas wait graph served by `GET /api/v1/work`.
//!
//! Pure state: no I/O, no signals. The runtime feeds it REST snapshots and
//! SSE removals. Edges are open async obligations, not blocked turns.
//!
//! Live-update contract (see `docs/api/sse.md`): `callback.fulfilled` /
//! `callback.failed` call [`WorkGraph::remove_callback`]; `callback.created`,
//! `agent.ask_agent` and terminations trigger a debounced refetch, applied
//! through [`WorkGraph::begin_fetch`] + [`WorkGraph::apply_snapshot`] so a
//! response that raced a removal can't resurrect a resolved edge.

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

    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub fn agent(&self, id: &str) -> Option<&WorkAgent> {
        self.agents.get(id)
    }

    /// Every endpoint of an open wait, by id.
    pub fn agents(&self) -> impl Iterator<Item = &WorkAgent> {
        self.agents.values()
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

    /// Agents `id` is waiting on, sorted and deduplicated.
    pub fn waits_on(&self, id: &str) -> Vec<&str> {
        self.neighbours(id, true)
    }

    /// Agents waiting on `id`, sorted and deduplicated.
    pub fn waited_on_by(&self, id: &str) -> Vec<&str> {
        self.neighbours(id, false)
    }

    fn neighbours(&self, id: &str, outgoing: bool) -> Vec<&str> {
        self.edges
            .values()
            .filter_map(|edge| match outgoing {
                true if edge.from == id => Some(edge.to.as_str()),
                false if edge.to == id => Some(edge.from.as_str()),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Topological cycles, not evidence of a deadlock: strongly connected
    /// components with ≥ 2 agents, sorted by member and first member.
    pub fn cycles(&self) -> Vec<Vec<String>> {
        let mut cycles: Vec<Vec<String>> = strongly_connected(&self.adjacency())
            .into_iter()
            .filter(|component| component.len() >= 2)
            .map(|component| component.into_iter().map(str::to_owned).collect())
            .collect();
        for cycle in &mut cycles {
            cycle.sort();
        }
        cycles.sort();
        cycles
    }

    /// Both endpoints belong to the same topological cycle.
    pub fn is_cycle_edge(&self, edge: &WorkEdge) -> bool {
        self.cycles()
            .iter()
            .any(|cycle| cycle.contains(&edge.from) && cycle.contains(&edge.to))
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

    /// All wait groups (weak components), each sorted, ordered by first member.
    pub fn wait_groups(&self) -> Vec<BTreeSet<String>> {
        let mut seen = HashSet::new();
        let mut groups = Vec::new();
        for id in self.agents.keys() {
            if seen.contains(id) {
                continue;
            }
            let group = self.wait_group(id);
            seen.extend(group.iter().cloned());
            groups.push(group);
        }
        groups
    }

    fn adjacency(&self) -> BTreeMap<&str, BTreeSet<&str>> {
        let mut adjacency: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for edge in self.edges.values() {
            adjacency
                .entry(edge.from.as_str())
                .or_default()
                .insert(edge.to.as_str());
            adjacency.entry(edge.to.as_str()).or_default();
        }
        adjacency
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
    fn chains_have_no_cycles_and_tails_are_not_cycle_members() {
        let graph = WorkGraph::from_snapshot(snapshot(&[("c1", "a", "b"), ("c2", "b", "c")]));
        assert!(graph.cycles().is_empty());

        // a→b→c→a plus a tail d→a: only the ring forms a cycle.
        let graph = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "c"),
            ("c3", "c", "a"),
            ("c4", "d", "a"),
        ]));
        assert_eq!(graph.cycles(), [vec!["a", "b", "c"]]);
        assert!(graph.is_cycle_edge(&edge("c3", "c", "a")));
        assert!(!graph.is_cycle_edge(&edge("c4", "d", "a")));
    }

    #[test]
    fn mutual_wait_and_separate_cycles() {
        let graph = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "a"),
            ("c3", "x", "y"),
            ("c4", "y", "x"),
            ("c5", "b", "x"),
        ]));
        assert_eq!(graph.cycles(), [vec!["a", "b"], vec!["x", "y"]]);
        assert!(!graph.is_cycle_edge(&edge("c5", "b", "x")));
        assert_eq!(graph.wait_groups(), [set(&["a", "b", "x", "y"])]);
    }

    #[test]
    fn self_edges_are_ignored() {
        let graph = WorkGraph::from_snapshot(snapshot(&[("c1", "a", "a")]));
        assert!(graph.is_empty());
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
        assert!(graph.is_empty());
        assert!(graph.agent("a").is_none(), "orphaned endpoints pruned");
        assert!(!graph.remove_callback("c2"));
    }

    #[test]
    fn resolving_a_callback_breaks_the_cycle() {
        let mut graph = WorkGraph::from_snapshot(snapshot(&[("c1", "a", "b"), ("c2", "b", "a")]));
        assert_eq!(graph.cycles(), [vec!["a", "b"]]);
        graph.remove_callback("c2");
        assert!(graph.cycles().is_empty());
        assert_eq!(graph.waits_on("a"), ["b"]);
        assert_eq!(graph.waited_on_by("b"), ["a"]);
    }

    #[test]
    fn termination_drops_the_agents_waits() {
        let mut graph = WorkGraph::from_snapshot(snapshot(&[
            ("c1", "a", "b"),
            ("c2", "b", "a"),
            ("c3", "c", "a"),
        ]));
        assert!(graph.remove_agent("a"));
        assert!(graph.is_empty());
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
        assert_eq!(
            graph.wait_groups(),
            [set(&["a", "b", "c"]), set(&["x", "y"])]
        );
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
        let edges: Vec<(String, String, String)> = (0..5000)
            .map(|i| {
                (
                    format!("c{i}"),
                    format!("n{i}"),
                    format!("n{}", (i + 1) % 5000),
                )
            })
            .collect();
        let refs: Vec<(&str, &str, &str)> = edges
            .iter()
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
        let graph = WorkGraph::from_snapshot(snapshot(&refs));
        assert_eq!(graph.cycles()[0].len(), 5000);
    }
}
