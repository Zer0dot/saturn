use crate::models::{AskedEdgesState, GraphState, NodePositions};

const NODE_DOM_PREFIX: &str = "graph-node:";
const EDGE_DOM_PREFIX: &str = "graph-edge:";
const ASKED_EDGE_DOM_PREFIX: &str = "graph-asked-edge:";

pub fn node_dom_id(id: &str) -> String {
    format!("{NODE_DOM_PREFIX}{id}")
}

pub fn edge_dom_id(from: &str, to: &str) -> String {
    format!("{EDGE_DOM_PREFIX}{from}:{to}")
}

pub fn asked_edge_dom_id(callback_id: &str) -> String {
    format!("{ASKED_EDGE_DOM_PREFIX}{callback_id}")
}

pub fn sync_document_positions(
    document: &web_sys::Document,
    graph: &GraphState,
    positions: &NodePositions,
    asked_edges: &AskedEdgesState,
) {
    for id in graph.nodes.keys() {
        let Some((x, y)) = positions.xy(id) else {
            continue;
        };
        if let Some(element) = document.get_element_by_id(&node_dom_id(id)) {
            let _ = element.set_attribute("transform", &format!("translate({x}, {y})"));
        }
    }

    for ((from, to), _) in graph.edges.iter().filter(|(_, edge)| edge.should_render()) {
        set_edge_position(document, &edge_dom_id(from, to), positions, from, to);
    }

    for (callback_id, edge) in &asked_edges.by_callback {
        set_edge_position(
            document,
            &asked_edge_dom_id(callback_id),
            positions,
            &edge.asker_id,
            &edge.target_id,
        );
    }
}

fn set_edge_position(
    document: &web_sys::Document,
    element_id: &str,
    positions: &NodePositions,
    from: &str,
    to: &str,
) {
    let Some(element) = document.get_element_by_id(element_id) else {
        return;
    };
    let Some((x1, y1, x2, y2)) = edge_position(positions, from, to) else {
        let _ = element.set_attribute("visibility", "hidden");
        return;
    };
    for (name, value) in [("x1", x1), ("y1", y1), ("x2", x2), ("y2", y2)] {
        let _ = element.set_attribute(name, &value.to_string());
    }
    let _ = element.set_attribute("visibility", "visible");
}

/// Line endpoints, or `None` while either node is unplaced.
pub(super) fn edge_position(
    positions: &NodePositions,
    from: &str,
    to: &str,
) -> Option<(f64, f64, f64, f64)> {
    let (x1, y1) = positions.xy(from)?;
    let (x2, y2) = positions.xy(to)?;
    Some((x1, y1, x2, y2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Position;

    #[test]
    fn edge_endpoints_need_both_nodes_placed() {
        let mut positions = NodePositions::default();
        positions.insert("a".into(), Position::at(1.0, 2.0));
        positions.insert("b".into(), Position::at(3.0, 4.0));
        positions.insert("c".into(), Position::at(5.0, 6.0));

        assert_eq!(
            edge_position(&positions, "a", "b"),
            Some((1.0, 2.0, 3.0, 4.0))
        );
        assert_eq!(
            edge_position(&positions, "b", "c"),
            Some((3.0, 4.0, 5.0, 6.0))
        );
        assert_eq!(edge_position(&positions, "a", "z"), None);
    }

    #[test]
    fn dom_ids_keep_regular_and_asked_edges_disjoint() {
        assert_eq!(node_dom_id("agent"), "graph-node:agent");
        assert_eq!(edge_dom_id("a", "b"), "graph-edge:a:b");
        assert_eq!(asked_edge_dom_id("a:b"), "graph-asked-edge:a:b");
    }
}
