pub(crate) mod connection;
mod cursors;
mod edge_line;
pub(crate) mod effect_node;
mod node;
mod particle;
mod workstream_hull;

pub use edge_line::EdgeLine;
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use workstream_hull::WorkstreamHulls;

use connection::{bezier_path, port_position, ConnectionLine};
use effect_node::{effect_port_position, EffectNodeRect};

use dioxus::prelude::*;

use crate::models::{GraphState, NodeCategory, NodePositions, PointerState, SimState, UiState};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let pointer = use_context::<Signal<PointerState>>();
    let ui = use_context::<Signal<UiState>>();
    let sim = use_context::<Signal<SimState>>();
    let mut hovered_conn = use_signal(|| None::<String>);

    let graph_read = graph.read();
    let positions_read = positions.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let pinned = ui_read.pinned_cards.clone();
    let creating = ui_read.creating_node;
    let connecting = ui_read.connecting_from.clone();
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
    let connections = graph_read.connections.clone();
    let nodes: Vec<_> = graph_read.nodes.values().cloned().collect();
    let effects: Vec<_> = graph_read.effects.values().cloned().collect();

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
                            // All user-drawn connections are tool connections (agent→effect)
                            let conn = graph.read().connections.iter()
                                .find(|c| c.id == id)
                                .map(|c| (c.from_node.clone(), c.to_node.clone()));

                            graph.write().connections.retain(|c| c.id != id);
                            hovered_conn.set(None);

                            if let Some((agent_id, effect_id)) = conn {
                                wasm_bindgen_futures::spawn_local(async move {
                                    if let Err(e) = crate::net::api::disconnect_effect(&agent_id, &effect_id).await {
                                        web_sys::console::warn_1(&format!("[disconnect_effect] {e}").into());
                                    }
                                });
                            }
                        },
                    }
                }
            }
        }

        // Connection preview bezier (during drag).
        // Always rendered, hidden via opacity — Dioxus 0.7 VDOM diffing crashes
        // (CharacterData/HierarchyRequestError) when conditional SVG elements are
        // inserted/removed during rapid re-renders. Remove workaround on Dioxus 0.8+.
        {
            let preview_path = connecting.as_ref().and_then(|(from_node_id, from_port_id)| {
                let (src_x, src_y) = positions_read.xy(from_node_id)?;

                // Source port position depends on node type
                let is_effect_src = graph_read.effects.contains_key(from_node_id);
                let (px, py) = if is_effect_src {
                    effect_port_position(src_x, src_y, from_port_id)
                } else {
                    port_position(src_x, src_y, from_port_id)
                };
                let (cx, cy) = camera.screen_to_world(ghost_screen_x, ghost_screen_y);

                // Find port kind across all categories
                let from_kind = [NodeCategory::Agent, NodeCategory::Effect].iter()
                    .flat_map(|c| c.ports().iter())
                    .find(|p| p.id == *from_port_id)
                    .map(|p| p.kind);

                // Snap to nearest valid target port within threshold
                let snap_radius = 25.0;
                let (tx, ty) = if let Some(fk) = from_kind {
                    let mut best: Option<(f64, f64, f64)> = None;
                    // Check agent nodes
                    for node in graph_read.nodes.values() {
                        if node.id == *from_node_id { continue; }
                        let Some((nx, ny)) = positions_read.xy(&node.id) else { continue };
                        for port in NodeCategory::Agent.ports() {
                            if fk.can_connect_either(port.kind) {
                                let (qx, qy) = port_position(nx, ny, port.id);
                                let dist = ((cx - qx).powi(2) + (cy - qy).powi(2)).sqrt();
                                if dist < snap_radius && (best.is_none() || dist < best.unwrap().0) {
                                    best = Some((dist, qx, qy));
                                }
                            }
                        }
                    }
                    // Check effect nodes
                    for effect in graph_read.effects.values() {
                        if effect.id == *from_node_id { continue; }
                        let Some((ex, ey)) = positions_read.xy(&effect.id) else { continue };
                        for port in NodeCategory::Effect.ports() {
                            if fk.can_connect_either(port.kind) {
                                let (qx, qy) = effect_port_position(ex, ey, port.id);
                                let dist = ((cx - qx).powi(2) + (cy - qy).powi(2)).sqrt();
                                if dist < snap_radius && (best.is_none() || dist < best.unwrap().0) {
                                    best = Some((dist, qx, qy));
                                }
                            }
                        }
                    }
                    best.map(|(_, bx, by)| (bx, by)).unwrap_or((cx, cy))
                } else {
                    (cx, cy)
                };

                let out_to_in = from_kind == Some(crate::models::PortKind::ToolOut);
                Some(bezier_path(px, py, tx, ty, out_to_in))
            });
            let (preview_d, preview_opacity) = match preview_path {
                Some(d) => (d, "0.5"),
                None => (String::new(), "0"),
            };
            rsx! {
                path {
                    d: "{preview_d}",
                    fill: "none",
                    stroke: "#3b82f6",
                    stroke_width: "2",
                    stroke_dasharray: "8,4",
                    stroke_opacity: "{preview_opacity}",
                    pointer_events: "none",
                }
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

        // Effect nodes
        for effect in effects {
            EffectNodeRect {
                key: "{effect.id}",
                id: effect.id.clone(),
                title: effect.title.clone(),
                selected: selected.as_deref() == Some(effect.id.as_str()) || pinned.contains(&effect.id),
            }
        }

        // Remote user cursors (above nodes, below DOM card overlays)
        cursors::RemoteCursors {}

        // Ghost preview when dragging a new node from sidebar.
        // Both rect (effect) and circle (agent) are always rendered, hidden via
        // opacity — same Dioxus 0.7 VDOM workaround as above.
        {
            let (ghost_visible, is_effect) = match creating {
                Some(t) => (true, t != "agent"),
                None => (false, false),
            };
            let ghost_opacity = if ghost_visible { "0.6" } else { "0" };
            let (gx, gy) = if ghost_visible {
                camera.screen_to_world(ghost_screen_x, ghost_screen_y)
            } else {
                (0.0, 0.0)
            };
            let effect_opacity = if ghost_visible && is_effect { "0.6" } else { "0" };
            let agent_opacity = if ghost_visible && !is_effect { "0.6" } else { "0" };
            let label_y = if is_effect {
                gy + effect_node::EFFECT_HEIGHT / 2.0 + 14.0
            } else {
                gy + NODE_RADIUS + 14.0
            };
            let stroke_color = if is_effect { "#8b5cf6" } else { "#3b82f6" };
            rsx! {
                rect {
                    x: "{gx - effect_node::EFFECT_WIDTH / 2.0}",
                    y: "{gy - effect_node::EFFECT_HEIGHT / 2.0}",
                    width: "{effect_node::EFFECT_WIDTH}",
                    height: "{effect_node::EFFECT_HEIGHT}",
                    rx: "{effect_node::EFFECT_RX}",
                    fill: "#1a1025",
                    stroke: "{stroke_color}",
                    stroke_width: "2",
                    stroke_dasharray: "6,3",
                    opacity: "{effect_opacity}",
                    pointer_events: "none",
                }
                circle {
                    cx: "{gx}",
                    cy: "{gy}",
                    r: "{NODE_RADIUS}",
                    fill: "#1e293b",
                    stroke: "{stroke_color}",
                    stroke_width: "2",
                    stroke_dasharray: "6,3",
                    opacity: "{agent_opacity}",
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
