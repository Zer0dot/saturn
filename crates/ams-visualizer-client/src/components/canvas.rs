use dioxus::prelude::*;

use crate::components::graph::GraphLayer;
use crate::components::graph::connection::port_position;
use crate::components::graph::effect_node::effect_port_position;
use crate::models::{
    AgentNode, Connection, EffectNode, GraphState, NodeCategory, NodePositions, PointerState,
    Position, SimState, UiState,
};
use crate::net::ws;

/// SVG canvas with pan/zoom. Full viewport between toolbar and status bar.
#[component]
pub fn Canvas() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();
    let mut sim = use_context::<Signal<SimState>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();
    let mut last_cursor_send = use_signal(|| 0.0f64);
    let mut last_position_send = use_signal(|| 0.0f64);

    let camera = ui.read().camera.clone();
    let transform = format!("translate({},{}) scale({})", camera.x, camera.y, camera.zoom);
    let cur = cursor(&ui.read());

    rsx! {
        svg {
            id: "canvas",
            class: "flex-1 w-full bg-gray-950",
            style: "min-height: 0; cursor: {cur};",

            // Pan: mousedown on empty space (skip if dragging, creating, or connecting)
            onmousedown: move |evt| {
                let ui_read = ui.read();
                if ui_read.dragging_node.is_none() && ui_read.creating_node.is_none() && ui_read.connecting_from.is_none() {
                    drop(ui_read);
                    let coords = evt.page_coordinates();
                    let mut ui_w = ui.write();
                    ui_w.panning = true;
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                    drop(ui_w);
                    let mut p = pointer.write();
                    p.last_mouse_x = coords.x;
                    p.last_mouse_y = coords.y;
                }
            },

            // Mousemove: handle pan, node drag, or creation preview
            onmousemove: move |evt| {
                let coords = evt.page_coordinates();
                let mx = coords.x;
                let my = coords.y;

                let ui_read = ui.read();
                let panning = ui_read.panning;
                let dragging = ui_read.dragging_node.clone();
                let creating = ui_read.creating_node.is_some();
                let connecting = ui_read.connecting_from.is_some();
                let zoom = ui_read.camera.zoom;
                drop(ui_read);
                let (last_x, last_y) = {
                    let p = pointer.peek();
                    (p.last_mouse_x, p.last_mouse_y)
                };

                if connecting {
                    // Track cursor for connection preview (element-relative coords)
                    let el = evt.element_coordinates();
                    let mut p = pointer.write();
                    p.last_mouse_x = el.x;
                    p.last_mouse_y = el.y;
                } else if creating {
                    // Track cursor for ghost preview (element-relative coords
                    // so screen_to_world works correctly with the camera transform)
                    let el = evt.element_coordinates();
                    let mut p = pointer.write();
                    p.last_mouse_x = el.x;
                    p.last_mouse_y = el.y;
                } else if panning {
                    let dx = mx - last_x;
                    let dy = my - last_y;
                    let mut ui_w = ui.write();
                    ui_w.camera.x += dx;
                    ui_w.camera.y += dy;
                    drop(ui_w);
                    let mut p = pointer.write();
                    p.last_mouse_x = mx;
                    p.last_mouse_y = my;
                } else if let Some(node_id) = dragging {
                    // Capture a position snapshot on the first frame of this
                    // drag so `broadcast_settle_diff` can later send updates
                    // for tethered neighbors the sim pushes while we drag.
                    if ui.peek().drag_snapshot.is_none() {
                        let snap: std::collections::HashMap<String, (f64, f64)> = positions
                            .read()
                            .positions
                            .iter()
                            .map(|(id, p)| (id.clone(), (p.x, p.y)))
                            .collect();
                        ui.write().drag_snapshot = Some(snap);
                    }

                    let dx = mx - last_x;
                    let dy = my - last_y;
                    let world_dx = dx / zoom;
                    let world_dy = dy / zoom;
                    let is_agent = graph.read().nodes.contains_key(&node_id);
                    let mut pos_w = positions.write();
                    let pos = pos_w.positions.entry(node_id.clone()).or_default();
                    pos.x += world_dx;
                    pos.y += world_dy;
                    pos.vx = 0.0;
                    pos.vy = 0.0;
                    if is_agent {
                        pos.pinned = true;
                    }
                    let (nx, ny) = (pos.x, pos.y);
                    drop(pos_w);

                    let now = js_sys::Date::now();
                    if now - last_position_send() >= 33.0 {
                        last_position_send.set(now);
                        ws::send_message(
                            &ws_socket,
                            &ws::ClientMessage::PositionUpdate {
                                node_id,
                                x: nx,
                                y: ny,
                            },
                        );
                    }
                    let mut p = pointer.write();
                    p.last_mouse_x = mx;
                    p.last_mouse_y = my;
                    drop(p);
                    // Only flip the sim on once per drag — writing every frame
                    // would re-render every `sim.read()` subscriber (HistoryView
                    // reads `sim.params.history_batch_size`) at 60Hz.
                    if !sim.peek().running {
                        sim.write().running = true;
                    }
                }

                // Broadcast cursor position to other users via viz-server WS.
                // Throttled to ~30Hz. Uses element coords → world space so
                // all users see the cursor at the same graph-relative position.
                // Note: `dragging` was moved above, so re-read from ui.
                if !panning && !connecting && !creating {
                    let now = js_sys::Date::now();
                    if now - last_cursor_send() >= 33.0 {
                        let el = evt.element_coordinates();
                        let cam = ui.read().camera.clone();
                        let (wx, wy) = cam.screen_to_world(el.x, el.y);
                        ws::send_message(
                            &ws_socket,
                            &ws::ClientMessage::Cursor { x: wx, y: wy },
                        );
                        last_cursor_send.set(now);
                    }
                }
            },

            // Mouseup: stop pan, drag, or place new node
            onmouseup: move |evt| {
                let mut ui_w = ui.write();

                // Connection drag — snap-connect if near a valid port, else cancel
                if let Some((from_node, from_port_id)) = ui_w.connecting_from.take() {
                    let el = evt.element_coordinates();
                    let (cx, cy) = ui_w.camera.screen_to_world(el.x, el.y);
                    drop(ui_w);

                    let snap_radius = 25.0;
                    // Find port kind across all categories
                    let from_kind = [NodeCategory::Agent, NodeCategory::Effect].iter()
                        .flat_map(|c| c.ports().iter())
                        .find(|p| p.id == from_port_id)
                        .map(|p| p.kind);

                    if let Some(fk) = from_kind {
                        let mut best: Option<(f64, String, &'static str)> = None;
                        let g = graph.read();
                        let pos_r = positions.read();
                        // Check agent ports
                        for node in g.nodes.values() {
                            if node.id == from_node { continue; }
                            let Some((nx, ny)) = pos_r.xy(&node.id) else { continue };
                            for port in NodeCategory::Agent.ports() {
                                if fk.can_connect_either(port.kind) {
                                    let (px, py) = port_position(nx, ny, port.id);
                                    let dist = ((cx - px).powi(2) + (cy - py).powi(2)).sqrt();
                                    if dist < snap_radius && (best.is_none() || dist < best.as_ref().unwrap().0) {
                                        best = Some((dist, node.id.clone(), port.id));
                                    }
                                }
                            }
                        }
                        // Check effect ports
                        for effect in g.effects.values() {
                            if effect.id == from_node { continue; }
                            let Some((ex, ey)) = pos_r.xy(&effect.id) else { continue };
                            for port in NodeCategory::Effect.ports() {
                                if fk.can_connect_either(port.kind) {
                                    let (px, py) = effect_port_position(ex, ey, port.id);
                                    let dist = ((cx - px).powi(2) + (cy - py).powi(2)).sqrt();
                                    if dist < snap_radius && (best.is_none() || dist < best.as_ref().unwrap().0) {
                                        best = Some((dist, effect.id.clone(), port.id));
                                    }
                                }
                            }
                        }
                        drop(pos_r);
                        drop(g);

                        if let Some((_, target_node, target_port)) = best {
                            // Normalize: ToolOut is always "from"
                            let (cn_from_node, cn_from_port, cn_to_node, cn_to_port) =
                                if from_port_id == "tool-out" {
                                    (from_node, from_port_id, target_node, target_port)
                                } else {
                                    (target_node, target_port, from_node, from_port_id)
                                };
                            let mut g = graph.write();
                            let duplicate = g.connections.iter().any(|c| {
                                c.from_node == cn_from_node && c.from_port == cn_from_port
                                    && c.to_node == cn_to_node && c.to_port == cn_to_port
                            });
                            if !duplicate {
                                let conn_id = format!("conn-{}", g.connections.len() + 1);
                                g.connections.push(Connection {
                                    id: conn_id.clone(),
                                    from_node: cn_from_node.clone(),
                                    from_port: cn_from_port,
                                    to_node: cn_to_node.clone(),
                                    to_port: cn_to_port,
                                });
                                drop(g);

                                // All user-drawn connections are tool connections (agent→effect)
                                let agent_id = cn_from_node;
                                let effect_id = cn_to_node;
                                let cid = conn_id;
                                wasm_bindgen_futures::spawn_local(async move {
                                    if let Err(e) = crate::net::api::connect_effect(&agent_id, &effect_id).await {
                                        web_sys::console::warn_1(&format!("[connect_effect] {e}").into());
                                        // Rollback: remove the local connection
                                        graph.write().connections.retain(|c| c.id != cid);
                                    }
                                });
                            }
                        }
                    }
                    return;
                }

                // Node creation from sidebar drag
                if let Some(node_type_id) = ui_w.creating_node.take() {
                    let el = evt.element_coordinates();
                    let (wx, wy) = ui_w.camera.screen_to_world(el.x, el.y);
                    let num = ui_w.next_node_number;
                    ui_w.next_node_number += 1;
                    drop(ui_w);

                    let local_id = format!("local-{num}");

                    match node_type_id {
                        "agent" => {
                            // Empty title — user types a name and commits with
                            // Enter (or the debounced save fires). Agent is not
                            // created in AMS until the user commits a name.
                            let node = AgentNode::new(
                                local_id.clone(), String::new(), None, None,
                            );
                            graph.write().nodes.insert(local_id.clone(), node);
                            positions.write().insert(
                                local_id.clone(),
                                Position { x: wx, y: wy, pinned: true, ..Default::default() },
                            );
                            sim.write().running = true;
                        }
                        _ => {
                            let title = format!("HTTP {num}");
                            let effect = EffectNode::new(local_id.clone(), title);
                            graph.write().effects.insert(local_id.clone(), effect);
                            positions.write().insert(local_id.clone(), Position::at(wx, wy));
                        }
                    }
                    ui.write().selected_node = Some(local_id);
                } else if ui_w.dragging_node.is_some() {
                    let node_id = ui_w.dragging_node.take().unwrap();
                    // Mark for settle-diff. SimLoop runs the broadcast on the
                    // next equilibrium; the 3s timeout below is a safety net
                    // in case the sim never settles (user keeps poking).
                    ui_w.pending_settle_broadcast = ui_w.drag_snapshot.is_some();
                    drop(ui_w);
                    // Unpin agent so physics resumes after release. Effects
                    // don't participate in sim so pinned state is irrelevant
                    // for them.
                    let (x, y) = {
                        let mut pos_w = positions.write();
                        let pos = pos_w.positions.entry(node_id.clone()).or_default();
                        pos.vx = 0.0;
                        pos.vy = 0.0;
                        pos.pinned = false;
                        (pos.x, pos.y)
                    };
                    ws::send_message(
                        &ws_socket,
                        &ws::ClientMessage::PositionUpdate {
                            node_id,
                            x,
                            y,
                        },
                    );
                    // Wake the sim so link/repulsion forces settle after the drag
                    sim.write().running = true;

                    // Safety timeout: if the sim never drops below equilibrium
                    // (e.g. user is still poking sliders), force the settle
                    // broadcast after 3s. If SimLoop already ran it,
                    // `pending_settle_broadcast` is false and this no-ops.
                    wasm_bindgen_futures::spawn_local(async move {
                        gloo_timers::future::TimeoutFuture::new(3000).await;
                        crate::helpers::drag_settle::broadcast_settle_diff(
                            ui, positions, ws_socket,
                        );
                    });
                } else {
                    ui_w.panning = false;
                    drop(ui_w);
                }
            },

            // Mouse leave: stop interactions
            onmouseleave: move |_| {
                let mut ui_w = ui.write();
                ui_w.panning = false;
                ui_w.creating_node = None;
                ui_w.connecting_from = None;
                let drag_id = ui_w.dragging_node.take();
                drop(ui_w);
                if let Some(id) = drag_id {
                    if let Some(pos) = positions.write().positions.get_mut(&id) {
                        pos.vx = 0.0;
                        pos.vy = 0.0;
                    }
                }
            },

            // Zoom: scroll wheel toward cursor
            onwheel: move |evt| {
                let delta = evt.delta();
                let zoom_factor = if delta.strip_units().y > 0.0 { 0.9 } else { 1.1 };

                let coords = evt.page_coordinates();
                let mx = coords.x;
                let my = coords.y;

                let mut ui_w = ui.write();
                let old_zoom = ui_w.camera.zoom;
                let new_zoom = (old_zoom * zoom_factor).clamp(0.1, 5.0);

                ui_w.camera.x = mx - (mx - ui_w.camera.x) * (new_zoom / old_zoom);
                ui_w.camera.y = my - (my - ui_w.camera.y) * (new_zoom / old_zoom);
                ui_w.camera.zoom = new_zoom;
            },

            // Background
            rect {
                width: "100%",
                height: "100%",
                fill: "#0a0a0f",
            }

            // Camera transform group
            g {
                transform: "{transform}",
                GraphLayer {}
            }
        }
    }
}

fn cursor(ui: &UiState) -> &'static str {
    if ui.creating_node.is_some() || ui.connecting_from.is_some() {
        "crosshair"
    } else if ui.dragging_node.is_some() || ui.panning {
        "grabbing"
    } else {
        "grab"
    }
}
