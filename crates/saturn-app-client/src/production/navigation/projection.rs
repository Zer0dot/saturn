//! Existing graph → controlled Shell view. No fetching, graph mutation, or goal inference.
use crate::models::{AgentNode, AgentStatus as RuntimeStatus, GraphState};
use saturn_app_client::surfaces::shell::{AgentCapabilities, AgentRow, AgentStatus, AvatarShape};
use std::collections::{HashMap, HashSet};

pub fn visible(node: &AgentNode) -> bool {
    node.status != RuntimeStatus::Terminated && node.ephemeral_parent_id.is_none()
}
pub fn persistent(node: &AgentNode) -> bool {
    visible(node) && !node.id.starts_with("local-") && node.ephemeral_parent_id.is_none()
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
    ephemeral_parent_id: Option<String>,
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
                    ephemeral_parent_id: node.ephemeral_parent_id.clone(),
                    avatar_path: node.avatar_path.clone(),
                },
            )
        })
        .collect()
}

#[cfg(test)]
pub fn rows(graph: &GraphState, favorites: &HashSet<String>, connected: bool) -> Vec<AgentRow> {
    rows_from_nodes(&nodes(graph), favorites, connected)
}

fn sorted(nodes: &mut [&NavigationNode]) {
    nodes.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
}
pub(super) fn rows_from_nodes(
    values: &HashMap<String, NavigationNode>,
    favorites: &HashSet<String>,
    connected: bool,
) -> Vec<AgentRow> {
    let nodes: HashMap<_, _> = values
        .iter()
        .map(|(id, node)| (id.as_str(), node))
        .collect();
    let mut children: HashMap<&str, Vec<&NavigationNode>> = HashMap::new();
    let mut roots = Vec::new();
    for node in nodes.values() {
        let parent = node
            .ephemeral_parent_id
            .as_deref()
            .or(node.parent_id.as_deref());
        if let Some(parent) = parent.filter(|p| *p != node.id && nodes.contains_key(p)) {
            children.entry(parent).or_default().push(*node);
        } else {
            roots.push(*node);
        }
    }
    sorted(&mut roots);
    for group in children.values_mut() {
        sorted(group);
    }
    let mut result = Vec::new();
    let mut visited = HashSet::new();
    fn walk(
        node: &NavigationNode,
        depth: u8,
        children: &HashMap<&str, Vec<&NavigationNode>>,
        seen: &mut HashSet<String>,
        result: &mut Vec<AgentRow>,
        favorites: &HashSet<String>,
        connected: bool,
    ) {
        if !seen.insert(node.id.clone()) {
            return;
        }
        result.push(AgentRow {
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
        });
        if let Some(group) = children.get(node.id.as_str()) {
            for child in group {
                walk(
                    child,
                    depth.saturating_add(1),
                    children,
                    seen,
                    result,
                    favorites,
                    connected,
                );
            }
        }
    }
    for root in roots {
        walk(
            root,
            0,
            &children,
            &mut visited,
            &mut result,
            favorites,
            connected,
        );
    }
    // Corrupt cycles/orphaned lineage are still discoverable, once each. Stable order.
    let mut remaining: Vec<_> = nodes.values().copied().collect();
    sorted(&mut remaining);
    for node in remaining {
        if !visited.contains(&node.id) {
            walk(
                node,
                0,
                &children,
                &mut visited,
                &mut result,
                favorites,
                connected,
            );
        }
    }
    result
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
            node("o", "Orphan", Some("missing")),
            node("x", "Cycle", Some("y")),
            node("y", "Cycle", Some("x")),
        ] {
            g.nodes.insert(n.id.clone(), n);
        }
        let got = rows(&g, &HashSet::new(), true);
        assert_eq!(got.len(), 6);
        assert_eq!(got.iter().filter(|n| n.id == "x").count(), 1);
        let i = got.iter().position(|n| n.id == "r").unwrap();
        assert_eq!(got[i + 1].id, "a");
        assert_eq!(got[i + 2].id, "b");
        assert_eq!(got[i + 1].depth, 1);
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
