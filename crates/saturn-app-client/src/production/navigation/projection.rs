//! Graph → controlled Shell view. No fetching or graph mutation.
use crate::models::{AgentNode, AgentStatus as RuntimeStatus, GraphState};
use saturn_app_client::surfaces::shell::{AgentCapabilities, AgentRow, AgentStatus, AvatarShape};
use std::collections::{HashMap, HashSet};

pub fn visible(node: &AgentNode) -> bool {
    node.status != RuntimeStatus::Terminated && node.ephemeral_parent_id.is_none()
}
pub fn persistent(node: &AgentNode) -> bool {
    visible(node) && !node.id.starts_with("local-")
}
pub fn capabilities(node: &AgentNode) -> AgentCapabilities {
    let persistent = persistent(node);
    AgentCapabilities {
        loadout: persistent,
        ask: persistent,
        stop: persistent
            && matches!(
                node.status,
                RuntimeStatus::Executing | RuntimeStatus::Reconnecting
            ),
        retry: persistent && node.status == RuntimeStatus::Errored,
        duplicate: persistent,
        favorite: visible(node) && !node.id.starts_with("local-"),
        // Root enables after the management controller is mounted.
        avatar: false,
        // No per-agent paused state, approved subtree Delete/Restore, or per-user sync API.
        resume: false,
        delete: false,
    }
}
pub fn status(status: &RuntimeStatus) -> AgentStatus {
    match status {
        RuntimeStatus::Idle => AgentStatus::Idle,
        RuntimeStatus::Executing => AgentStatus::Working,
        RuntimeStatus::Reconnecting => AgentStatus::Reconnecting,
        RuntimeStatus::Errored => AgentStatus::Error,
        // Terminated is excluded, never displayed as a fake Idle/Done row.
        RuntimeStatus::Terminated => AgentStatus::Idle,
    }
}
#[derive(Clone, PartialEq)]
pub(super) struct NavigationNode {
    id: String,
    title: String,
    role: Option<String>,
    status: RuntimeStatus,
    parent_id: Option<String>,
    avatar_path: Option<String>,
}

pub(super) fn nodes(graph: &GraphState) -> HashMap<String, NavigationNode> {
    graph
        .nodes
        .iter()
        .filter(|(_, node)| visible(node))
        .map(|(id, node)| {
            (
                id.clone(),
                NavigationNode {
                    id: node.id.clone(),
                    title: node.title.clone(),
                    role: node.role.clone(),
                    status: node.status.clone(),
                    parent_id: node.parent_id.clone(),
                    avatar_path: node.avatar_path.clone(),
                },
            )
        })
        .collect()
}

#[cfg(test)]
fn rows(graph: &GraphState, favorites: &HashSet<String>, connected: bool) -> Vec<AgentRow> {
    rows_from_nodes(&nodes(graph), favorites, connected)
}

fn sorted(nodes: &mut [&NavigationNode]) {
    nodes.sort_by_cached_key(|node| (node.title.to_lowercase(), node.id.as_str()));
}
pub(super) fn rows_from_nodes(
    nodes: &HashMap<String, NavigationNode>,
    favorites: &HashSet<String>,
    connected: bool,
) -> Vec<AgentRow> {
    let mut children: HashMap<&str, Vec<&NavigationNode>> = HashMap::new();
    let mut roots = Vec::new();
    for node in nodes.values() {
        match node.parent_id.as_deref() {
            Some(parent) if parent != node.id && nodes.contains_key(parent) => {
                children.entry(parent).or_default().push(node);
            }
            _ => roots.push(node),
        }
    }
    sorted(&mut roots);
    for group in children.values_mut() {
        sorted(group);
    }
    // Cycles and orphaned lineage still show, once each, after the true roots.
    let mut all: Vec<_> = nodes.values().collect();
    sorted(&mut all);
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for start in roots.into_iter().chain(all) {
        let mut stack = vec![(start, 0u8)];
        while let Some((node, depth)) = stack.pop() {
            if !seen.insert(node.id.as_str()) {
                continue;
            }
            result.push(row(node, depth, favorites, connected));
            if let Some(group) = children.get(node.id.as_str()) {
                let next = depth.saturating_add(1);
                stack.extend(group.iter().rev().map(|child| (*child, next)));
            }
        }
    }
    result
}

fn row(node: &NavigationNode, depth: u8, favorites: &HashSet<String>, connected: bool) -> AgentRow {
    AgentRow {
        avatar_src: node
            .avatar_path
            .as_deref()
            .map(crate::helpers::files::upload_url),
        id: node.id.clone(),
        name: node.title.clone(),
        role: node.role.clone().unwrap_or_default(),
        initial: node
            .title
            .chars()
            .find(|c| !c.is_whitespace())
            .map(|c| c.to_uppercase().collect())
            .unwrap_or_else(|| "?".into()),
        shape: AvatarShape::Circle,
        depth,
        status: status(&node.status),
        stale: !connected,
        favorite: favorites.contains(&node.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn node(id: &str, name: &str, parent: Option<&str>) -> AgentNode {
        AgentNode::new(
            id.into(),
            name.into(),
            None,
            parent.map(str::to_owned),
            None,
        )
    }
    #[test]
    fn stable_depth_first_order_duplicate_names_orphan_and_cycles() {
        let mut g = GraphState::default();
        for n in [
            node("r", "Zeta", None),
            node("b", "Same", Some("r")),
            node("a", "Same", Some("r")),
            node("c", "Child", Some("a")),
            node("o", "Orphan", Some("missing")),
            node("x", "Cycle", Some("y")),
            node("y", "Cycle", Some("x")),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        let got: Vec<_> = rows(&g, &HashSet::new(), true)
            .into_iter()
            .map(|row| (row.id, row.depth))
            .collect();
        let want = [
            ("o", 0),
            ("r", 0),
            ("a", 1),
            ("c", 2),
            ("b", 1),
            ("x", 0),
            ("y", 1),
        ];
        assert_eq!(got, want.map(|(id, depth)| (id.to_owned(), depth)));
    }
    #[test]
    fn truthful_stale_status_and_terminated_are_not_idle_rows() {
        let mut g = GraphState::default();
        let mut n = node("a", "A", None);
        n.status = RuntimeStatus::Executing;
        g.nodes.insert("a".into(), n);
        let mut dead = node("dead", "Dead", None);
        dead.status = RuntimeStatus::Terminated;
        g.nodes.insert("dead".into(), dead);
        let r = rows(&g, &HashSet::from(["a".into()]), false);
        assert_eq!(r.len(), 1);
        assert!(r[0].stale);
        assert!(r[0].favorite);
        assert_eq!(r[0].status, AgentStatus::Working);
    }
    #[test]
    fn stored_avatar_projection_uses_the_existing_authenticated_upload_route() {
        let mut graph = GraphState::default();
        let mut value = node("a", "A", None);
        value.avatar_path = Some("/data/uploads/stored-avatar.png".into());
        graph.nodes.insert("a".into(), value);
        assert_eq!(
            rows(&graph, &HashSet::new(), true)[0].avatar_src.as_deref(),
            Some("/api/v1/files/stored-avatar.png")
        );
        graph.nodes.get_mut("a").unwrap().avatar_path = None;
        assert!(rows(&graph, &HashSet::new(), true)[0].avatar_src.is_none());
    }

    #[test]
    fn no_fake_resume_delete_or_lifecycle_on_local_ephemeral() {
        let mut n = node("a", "A", None);
        n.status = RuntimeStatus::Errored;
        let c = capabilities(&n);
        assert!(c.retry && c.duplicate);
        assert!(!c.stop);
        assert!(!c.resume && !c.delete);
        n.ephemeral_parent_id = Some("p".into());
        let c = capabilities(&n);
        assert!(!c.retry && !c.duplicate && !c.loadout);
        n.ephemeral_parent_id = None;
        n.id = "local-1".into();
        assert_eq!(capabilities(&n), AgentCapabilities::default());
    }
    #[test]
    fn answer_only_forks_are_not_navigation_agents_and_graph_records_remain() {
        let mut graph = GraphState::default();
        graph
            .nodes
            .insert("p".into(), node("p", "Ask ordinary agent", None));
        graph
            .nodes
            .insert("child".into(), node("child", "Persistent child", Some("p")));
        let mut fork = node("fork", "Same ordinary title", Some("other"));
        fork.ephemeral_parent_id = Some("p".into());
        graph.nodes.insert("fork".into(), fork);
        let favorites = HashSet::from(["p".into(), "fork".into()]);
        for state in [
            RuntimeStatus::Idle,
            RuntimeStatus::Executing,
            RuntimeStatus::Errored,
            RuntimeStatus::Terminated,
        ] {
            graph.nodes.get_mut("fork").unwrap().status = state;
            let projected = rows(&graph, &favorites, true);
            assert_eq!(
                projected
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                ["p", "child"]
            );
            assert!(projected[0].favorite);
            assert_eq!(projected[1].depth, 1);
            assert!(graph.nodes.contains_key("fork"));
        }
        graph.nodes.get_mut("p").unwrap().title = "Same ordinary title".into();
        assert_eq!(
            rows(&graph, &favorites, true).len(),
            2,
            "titles never determine fork identity"
        );
        assert!(!capabilities(&graph.nodes["fork"]).favorite);
    }
}
