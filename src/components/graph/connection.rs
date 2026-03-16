use dioxus::prelude::*;

use crate::models::{GraphState, NodeCategory};

use super::node::NODE_RADIUS;

/// Compute the world position of a port on a node.
pub fn port_position(node_x: f64, node_y: f64, port_id: &str) -> (f64, f64) {
    let port = NodeCategory::Agent
        .ports()
        .iter()
        .find(|p| p.id == port_id);
    match port {
        Some(p) => (
            node_x + NODE_RADIUS * p.angle.cos(),
            node_y + NODE_RADIUS * p.angle.sin(),
        ),
        None => (node_x, node_y),
    }
}

/// Build an SVG cubic bezier path string between two points.
pub fn bezier_path(x1: f64, y1: f64, x2: f64, y2: f64) -> String {
    let dx = (x2 - x1).abs();
    let offset = dx.mul_add(0.4, 0.0).max(50.0);
    format!("M {x1},{y1} C {},{y1} {},{y2} {x2},{y2}", x1 + offset, x2 - offset)
}

/// Renders a bezier connection between two ports.
#[component]
pub fn ConnectionLine(
    from_node: String,
    from_port: String,
    to_node: String,
    to_port: String,
) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let g = graph.read();

    let from = g.nodes.get(&from_node);
    let to = g.nodes.get(&to_node);

    let (x1, y1, x2, y2) = match (from, to) {
        (Some(f), Some(t)) => {
            let (px1, py1) = port_position(f.x, f.y, &from_port);
            let (px2, py2) = port_position(t.x, t.y, &to_port);
            (px1, py1, px2, py2)
        }
        _ => return rsx! {},
    };

    let path = bezier_path(x1, y1, x2, y2);

    rsx! {
        path {
            d: "{path}",
            fill: "none",
            stroke: "#3b82f6",
            stroke_width: "2",
            stroke_opacity: "0.7",
            pointer_events: "none",
        }
    }
}
