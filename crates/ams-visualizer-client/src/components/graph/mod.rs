mod cursors;
mod edge_line;
mod node;
mod particle;
mod workstream_hull;

pub use edge_line::EdgeLine;
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use workstream_hull::WorkstreamHulls;

use dioxus::prelude::*;

use crate::models::{GraphState, NodePositions, PointerState, SimState, UiState};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let pointer = use_context::<Signal<PointerState>>();
    let ui = use_context::<Signal<UiState>>();
    let sim = use_context::<Signal<SimState>>();

    let graph_read = graph.read();
    let _positions_read = positions.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let pinned = ui_read.pinned_cards.clone();
    let creating = ui_read.creating_node;
    let camera = ui_read.camera.clone();
    drop(ui_read);
    let (ghost_screen_x, ghost_screen_y) = {
        let p = pointer.read();
        (p.last_mouse_x, p.last_mouse_y)
    };

    let (fade_duration, min_opacity) = {
        let p = &sim.read().params;
        (p.edge_fade_duration_secs, p.edge_min_opacity)
    };
    let now = js_sys::Date::now() / 1000.0;
    let edges: Vec<_> = graph_read
        .edges
        .values()
        .filter(|e| e.should_render())
        .map(|e| (e.clone(), e.opacity(now, fade_duration, min_opacity)))
        .collect();
    let nodes: Vec<_> = graph_read.nodes.values().cloned().collect();

    rsx! {
        // Arrowhead marker definition
        defs {
            marker {
                id: "arrowhead",
                marker_width: "10",
                marker_height: "7",
                ref_x: "28",
                ref_y: "3.5",
                orient: "auto",
                fill: "#475569",
                polygon {
                    points: "0 0, 10 3.5, 0 7",
                }
            }
        }

        // Workstream hulls (behind everything)
        WorkstreamHulls {}

        // Edges
        for (edge, edge_opacity) in edges {
            EdgeLine {
                key: "{edge.from}-{edge.to}",
                from_id: edge.from.clone(),
                to_id: edge.to.clone(),
                message_count: edge.message_count,
                pending_callback: edge.has_pending_callback(),
                edge_opacity,
            }
        }

        // Particles (animated messages)
        ParticleLayer {}

        // Nodes
        for node in nodes {
            NodeCircle {
                key: "{node.id}",
                id: node.id.clone(),
                title: node.title.clone(),
                status: node.status.clone(),
                workstream: node.workstream.clone(),
                inbox_count: node.inbox_count,
                selected: selected.as_deref() == Some(node.id.as_str()) || pinned.contains(&node.id),
                compacting: node.compacting,
                interrupted: node.interrupted,
            }
        }

        // Remote user cursors (above nodes, below DOM card overlays)
        cursors::RemoteCursors {}

        // Ghost preview when dragging a new agent from the sidebar.
        // Always rendered, hidden via opacity — Dioxus 0.7 VDOM workaround.
        {
            let ghost_visible = creating.is_some();
            let ghost_opacity = if ghost_visible { "0.6" } else { "0" };
            let (gx, gy) = if ghost_visible {
                camera.screen_to_world(ghost_screen_x, ghost_screen_y)
            } else {
                (0.0, 0.0)
            };
            let label_y = gy + NODE_RADIUS + 14.0;
            rsx! {
                circle {
                    cx: "{gx}",
                    cy: "{gy}",
                    r: "{NODE_RADIUS}",
                    fill: "#1e293b",
                    stroke: "#3b82f6",
                    stroke_width: "2",
                    stroke_dasharray: "6,3",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                }
                text {
                    x: "{gx}",
                    y: "{label_y}",
                    text_anchor: "middle",
                    fill: "#94a3b8",
                    font_size: "11",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                    class: "node-label",
                    "Drop to place"
                }
            }
        }
    }
}
