mod edge_line;
mod node;
mod particle;
mod workstream_hull;

pub use edge_line::EdgeLine;
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use workstream_hull::WorkstreamHulls;

use dioxus::prelude::*;

use crate::models::{GraphState, UiState};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();

    let graph_read = graph.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let pinned = ui_read.pinned_cards.clone();
    let creating = ui_read.creating_node.is_some();
    let ghost_screen_x = ui_read.last_mouse_x;
    let ghost_screen_y = ui_read.last_mouse_y;
    let camera = ui_read.camera.clone();
    drop(ui_read);

    let edges: Vec<_> = graph_read.edges.values().cloned().collect();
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
        for edge in edges {
            EdgeLine {
                key: "{edge.from}-{edge.to}",
                from_id: edge.from.clone(),
                to_id: edge.to.clone(),
                message_count: edge.message_count,
                pending_callback: edge.has_pending_callback(),
            }
        }

        // Particles (animated messages)
        ParticleLayer {}

        // Nodes on top
        for node in nodes {
            NodeCircle {
                key: "{node.id}",
                id: node.id.clone(),
                title: node.title.clone(),
                status: node.status.clone(),
                workstream: node.workstream.clone(),
                x: node.x,
                y: node.y,
                inbox_count: node.inbox_count,
                selected: selected.as_deref() == Some(node.id.as_str()) || pinned.contains(&node.id),
                compacting: node.compacting,
                interrupted: node.interrupted,
            }
        }

        // Ghost preview when dragging a new node from sidebar
        if creating {
            {
                let (gx, gy) = camera.screen_to_world(ghost_screen_x, ghost_screen_y);
                rsx! {
                    circle {
                        cx: "{gx}",
                        cy: "{gy}",
                        r: "{NODE_RADIUS}",
                        fill: "#1e293b",
                        stroke: "#3b82f6",
                        stroke_width: "2",
                        stroke_dasharray: "6,3",
                        opacity: "0.6",
                        pointer_events: "none",
                    }
                    text {
                        x: "{gx}",
                        y: "{gy + NODE_RADIUS + 14.0}",
                        text_anchor: "middle",
                        fill: "#94a3b8",
                        font_size: "11",
                        opacity: "0.6",
                        pointer_events: "none",
                        class: "node-label",
                        "Drop to place"
                    }
                }
            }
        }
    }
}
