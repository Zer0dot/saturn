pub(crate) mod connection;
mod edge_line;
mod node;
mod particle;
mod workstream_hull;

pub use edge_line::EdgeLine;
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use workstream_hull::WorkstreamHulls;

use connection::{bezier_path, port_position, ConnectionLine};

use dioxus::prelude::*;

use crate::models::{GraphState, NodeCategory, UiState};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();
    let mut hovered_conn = use_signal(|| None::<String>);

    let graph_read = graph.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let pinned = ui_read.pinned_cards.clone();
    let creating = ui_read.creating_node.is_some();
    let connecting = ui_read.connecting_from.clone();
    let ghost_screen_x = ui_read.last_mouse_x;
    let ghost_screen_y = ui_read.last_mouse_y;
    let camera = ui_read.camera.clone();
    drop(ui_read);

    let edges: Vec<_> = graph_read.edges.values().cloned().collect();
    let connections = graph_read.connections.clone();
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

        // User-drawn connections (bezier curves)
        for conn in connections.iter() {
            {
                let is_hovered = hovered_conn() == Some(conn.id.clone());
                let hover_id = conn.id.clone();
                rsx! {
                    ConnectionLine {
                        key: "{conn.id}",
                        conn_id: conn.id.clone(),
                        from_node: conn.from_node.clone(),
                        from_port: conn.from_port.to_string(),
                        to_node: conn.to_node.clone(),
                        to_port: conn.to_port.to_string(),
                        hovered: is_hovered,
                        on_hover: move |hovering: bool| {
                            hovered_conn.set(if hovering { Some(hover_id.clone()) } else { None });
                        },
                        on_delete: move |id: String| {
                            graph.write().connections.retain(|c| c.id != id);
                            hovered_conn.set(None);
                        },
                    }
                }
            }
        }

        // Connection preview bezier (during drag)
        {
            let preview_path = connecting.as_ref().and_then(|(from_node_id, from_port_id)| {
                let sn = graph_read.nodes.get(from_node_id)?;
                let (px, py) = port_position(sn.x, sn.y, from_port_id);
                let (cx, cy) = camera.screen_to_world(ghost_screen_x, ghost_screen_y);

                // Snap to nearest valid target port within threshold
                let snap_radius = 25.0; // world units
                let from_kind = NodeCategory::Agent.ports().iter()
                    .find(|p| p.id == *from_port_id)
                    .map(|p| p.kind);
                let (tx, ty) = if let Some(fk) = from_kind {
                    let mut best: Option<(f64, f64, f64)> = None; // (dist, x, y)
                    for node in graph_read.nodes.values() {
                        if node.id == *from_node_id || node.is_user_node() {
                            continue;
                        }
                        for port in NodeCategory::Agent.ports() {
                            if fk.can_connect_either(port.kind) {
                                let (qx, qy) = port_position(node.x, node.y, port.id);
                                let dist = ((cx - qx).powi(2) + (cy - qy).powi(2)).sqrt();
                                if dist < snap_radius
                                    && (best.is_none() || dist < best.unwrap().0)
                                {
                                    best = Some((dist, qx, qy));
                                }
                            }
                        }
                    }
                    best.map(|(_, bx, by)| (bx, by)).unwrap_or((cx, cy))
                } else {
                    (cx, cy)
                };

                // Control point direction depends on source port kind:
                // MessageOut → extends right (out_to_in=true)
                // MessageIn → extends left (out_to_in=false)
                let out_to_in = from_kind == Some(crate::models::PortKind::MessageOut);
                Some(bezier_path(px, py, tx, ty, out_to_in))
            });
            match preview_path {
                Some(ref d) => rsx! {
                    path {
                        d: "{d}",
                        fill: "none",
                        stroke: "#3b82f6",
                        stroke_width: "2",
                        stroke_dasharray: "8,4",
                        stroke_opacity: "0.5",
                        pointer_events: "none",
                    }
                },
                None => rsx! {},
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
