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
/// `out_to_in` indicates the control point direction: true = source pushes right,
/// target pushes left (standard MessageOut→MessageIn). false = reversed.
pub fn bezier_path(x1: f64, y1: f64, x2: f64, y2: f64, out_to_in: bool) -> String {
    let dx = (x2 - x1).abs();
    let offset = dx.mul_add(0.4, 0.0).max(50.0);
    let (c1x, c2x) = if out_to_in {
        (x1 + offset, x2 - offset)
    } else {
        (x1 - offset, x2 + offset)
    };
    format!("M {x1},{y1} C {c1x},{y1} {c2x},{y2} {x2},{y2}")
}

/// Renders a bezier connection between two ports with an invisible hit path
/// for hover detection and right-click deletion.
#[component]
pub fn ConnectionLine(
    conn_id: String,
    from_node: String,
    from_port: String,
    to_node: String,
    to_port: String,
    hovered: bool,
    on_hover: EventHandler<bool>,
    on_delete: EventHandler<String>,
) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let g = graph.read();

    // Look up node positions from both agents and effects
    let from_pos = g.nodes.get(&from_node).map(|n| (n.x, n.y))
        .or_else(|| g.effects.get(&from_node).map(|e| (e.x, e.y)));
    let to_pos = g.nodes.get(&to_node).map(|n| (n.x, n.y))
        .or_else(|| g.effects.get(&to_node).map(|e| (e.x, e.y)));

    let (x1, y1, x2, y2) = match (from_pos, to_pos) {
        (Some((fx, fy)), Some((tx, ty))) => {
            let is_from_effect = g.effects.contains_key(&from_node);
            let is_to_effect = g.effects.contains_key(&to_node);
            let (px1, py1) = if is_from_effect {
                super::effect_node::effect_port_position(fx, fy, &from_port)
            } else {
                port_position(fx, fy, &from_port)
            };
            let (px2, py2) = if is_to_effect {
                super::effect_node::effect_port_position(tx, ty, &to_port)
            } else {
                port_position(tx, ty, &to_port)
            };
            (px1, py1, px2, py2)
        }
        _ => return rsx! {},
    };

    let path = bezier_path(x1, y1, x2, y2, true);

    let (stroke_w, opacity) = if hovered { ("3", "1.0") } else { ("2", "0.7") };
    let delete_id = conn_id.clone();

    rsx! {
        // Hit path — invisible, wide stroke for hover/click detection
        path {
            d: "{path}",
            fill: "none",
            stroke: "transparent",
            stroke_width: "12",
            pointer_events: "stroke",
            cursor: "pointer",
            onmouseenter: move |_| on_hover.call(true),
            onmouseleave: move |_| on_hover.call(false),
            oncontextmenu: move |evt| {
                evt.prevent_default();
                evt.stop_propagation();
                on_delete.call(delete_id.clone());
            },
        }
        // Visible path
        path {
            d: "{path}",
            fill: "none",
            stroke: "#3b82f6",
            stroke_width: "{stroke_w}",
            stroke_opacity: "{opacity}",
            pointer_events: "none",
        }
    }
}
