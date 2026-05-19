use dioxus::prelude::*;

use crate::models::NodePositions;

#[component]
pub fn EdgeLine(
    from_id: String,
    to_id: String,
    message_count: u32,
    pending_callback: bool,
    edge_opacity: f64,
) -> Element {
    let positions = use_context::<Signal<NodePositions>>();
    let p = positions.read();

    let (x1, y1) = match p.xy(&from_id) {
        Some(pos) => pos,
        None => return rsx! {},
    };
    let (x2, y2) = match p.xy(&to_id) {
        Some(pos) => pos,
        None => return rsx! {},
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

/// Dotted blue edge from an `ask_agent` asker to the target while a fork is
/// answering. Renders only the asker→target line, not the fork — the fork
/// itself orbits the target. Removed when the callback resolves.
#[component]
pub fn AskedEdgeLine(asker_id: String, target_id: String) -> Element {
    let positions = use_context::<Signal<NodePositions>>();
    let p = positions.read();

    let (x1, y1) = match p.xy(&asker_id) {
        Some(pos) => pos,
        None => return rsx! {},
    };
    let (x2, y2) = match p.xy(&target_id) {
        Some(pos) => pos,
        None => return rsx! {},
    };

    rsx! {
        line {
            x1: "{x1}",
            y1: "{y1}",
            x2: "{x2}",
            y2: "{y2}",
            stroke: "#60a5fa",
            stroke_width: "1.5",
            stroke_dasharray: "4,4",
            opacity: "0.7",
            pointer_events: "none",
        }
    }
}
