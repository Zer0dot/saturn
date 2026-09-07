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
    let Some(position) = edge_position(positions, from, to) else {
        let _ = element.set_attribute("visibility", "hidden");
        return;
    };
    let _ = element.set_attribute("x1", &position.x1.to_string());
    let _ = element.set_attribute("y1", &position.y1.to_string());
    let _ = element.set_attribute("x2", &position.x2.to_string());
    let _ = element.set_attribute("y2", &position.y2.to_string());
    let _ = element.set_attribute("visibility", "visible");
}

#[derive(Debug, PartialEq)]
struct EdgePosition {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

fn edge_position(positions: &NodePositions, from: &str, to: &str) -> Option<EdgePosition> {
    let (x1, y1) = positions.xy(from)?;
    let (x2, y2) = positions.xy(to)?;
    Some(EdgePosition { x1, y1, x2, y2 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Position;

    #[test]
    fn edge_batch_resolves_each_complete_topology_edge_once() {
        let mut positions = NodePositions::default();
        positions.insert("a".into(), Position::at(1.0, 2.0));
        positions.insert("b".into(), Position::at(3.0, 4.0));
        positions.insert("c".into(), Position::at(5.0, 6.0));

        let updates: Vec<_> = [("a", "b"), ("b", "c"), ("a", "z")]
            .into_iter()
            .filter_map(|(from, to)| edge_position(&positions, from, to))
            .collect();

        assert_eq!(
            updates,
            vec![
                EdgePosition {
                    x1: 1.0,
                    y1: 2.0,
                    x2: 3.0,
                    y2: 4.0,
                },
                EdgePosition {
                    x1: 3.0,
                    y1: 4.0,
                    x2: 5.0,
                    y2: 6.0,
                },
            ]
        );
    }

    #[test]
    fn dom_ids_keep_regular_and_asked_edges_disjoint() {
        assert_eq!(node_dom_id("agent"), "graph-node:agent");
        assert_eq!(edge_dom_id("a", "b"), "graph-edge:a:b");
        assert_eq!(asked_edge_dom_id("a:b"), "graph-asked-edge:a:b");
    }
}
