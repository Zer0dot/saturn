use dioxus::prelude::*;

use crate::models::GraphState;

#[component]
pub fn EdgeLine(
    from_id: String,
    to_id: String,
    message_count: u32,
    pending_callback: bool,
    edge_opacity: f64,
) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let graph_read = graph.read();

    let from_node = graph_read.nodes.get(&from_id);
    let to_node = graph_read.nodes.get(&to_id);

    let (x1, y1, x2, y2) = match (from_node, to_node) {
        (Some(f), Some(t)) => (f.x, f.y, t.x, t.y),
        _ => return rsx! {},
    };

    // Log-scale thickness: 1 + ln(1 + count)
    let thickness = 1.0 + (1.0 + message_count as f64).ln();

    let (stroke, dash) = if pending_callback {
        ("#3b82f6", "8,4")
    } else {
        ("#334155", "")
    };

    rsx! {
        line {
            x1: "{x1}",
            y1: "{y1}",
            x2: "{x2}",
            y2: "{y2}",
            stroke: "{stroke}",
            stroke_width: "{thickness}",
            stroke_dasharray: "{dash}",
            opacity: "{edge_opacity}",
            marker_end: "url(#arrowhead)",
        }
    }
}
