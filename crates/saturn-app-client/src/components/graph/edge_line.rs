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

    // Log-scale weight: 0.8 at a fresh edge, ~1.15 at 10 msgs, ~1.5 at 100.
    let thickness = 0.8 + (1.0 + message_count as f64).ln() * 0.15;

    // Pending-callback edges pop amber (unmissable); resolved ones stay whisper-gold.
    let (stroke, dash) = if pending_callback {
        ("rgba(232,154,60,0.85)", "8,4")
    } else {
        ("rgba(212,168,87,0.42)", "")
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

/// Dashed edge from an `ask_agent` asker to the target while a fork answers
/// (the fork itself orbits the target, rendered elsewhere). Removed on resolve.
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
            // Higher opacity than resolved edges so the transient ask reads as live.
            stroke: "rgba(212,168,87,0.75)",
            stroke_width: "1.2",
            stroke_dasharray: "4,4",
            opacity: "1",
            pointer_events: "none",
        }
    }
}
