use dioxus::prelude::*;

use crate::components::graph::{
    BackdropDefs, GraphLayer, ViewportBackdrop, ViewportRingBand, ViewportStarfield,
};
use crate::models::{
    AgentNode, AgentStatus, GraphState, NodePositions, PointerState, Position, RestoreDraft,
    SimState, ToastKind, ToastState, UiState,
};
use crate::net::ws;

/// SVG canvas with pan/zoom. Fills the viewport below the toolbar.
#[component]
pub fn Canvas() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();
    let mut sim = use_context::<Signal<SimState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let ws_socket = use_context::<Signal<Option<web_sys::WebSocket>>>();
    let mut last_cursor_send = use_signal(|| 0.0f64);
    let mut last_position_send = use_signal(|| 0.0f64);

    let camera = ui.read().camera.clone();
    let transform = format!(
        "translate({},{}) scale({})",
        camera.x, camera.y, camera.zoom
    );
    let cur = cursor(&ui.read());

    rsx! {
        svg {
            id: "canvas",
            class: "flex-1 w-full bg-gray-950",
            style: "min-height: 0; cursor: {cur};",

            // Pan: mousedown on empty space (skip if dragging or creating).
            // Also explicitly dismisses any open floating panels — native
            // popover light-dismiss is unreliable when the click target is
            // inside an SVG, so we close them ourselves.
            onmousedown: move |evt| {
                let ui_read = ui.read();
                if ui_read.dragging_node.is_none()
                    && ui_read.creating_node.is_none()
                    && ui_read.restoring_agent.is_none()
                {
                    let close_questions = ui_read.questions_panel_open;
                    let close_files = ui_read.files_panel_open;
                    drop(ui_read);
                    // Page coords seed the click-vs-drag threshold (compared
                    // against page coords in the node click handler); the ghost
                    // pointer tracks canvas-element coords.
                    let coords = evt.page_coordinates();
                    let el = evt.element_coordinates();
                    let mut ui_w = ui.write();
                    ui_w.panning = true;
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                    if close_questions { ui_w.questions_panel_open = false; }
                    if close_files { ui_w.files_panel_open = false; }
                    drop(ui_w);
                    let mut p = pointer.write();
                    p.last_mouse_x = el.x;
                    p.last_mouse_y = el.y;
                }
            },

            // Mousemove: handle pan, node drag, or creation preview.
            // Coordinates are canvas-element-relative (the SVG is the event
            // target and doesn't move under pan/zoom), so gesture deltas stay
            // correct and `last_mouse_*` always lands in the frame the placement
            // ghost reads — no page/element frame mismatch after a pan or drag.
            onmousemove: move |evt| {
                let el = evt.element_coordinates();
                let mx = el.x;
                let my = el.y;

                let ui_read = ui.read();
                let panning = ui_read.panning;
                let dragging = ui_read.dragging_node.clone();
                // Both placement modes (new-agent + restore) track the cursor to
                // drive the ghost preview.
                let creating = ui_read.creating_node.is_some() || ui_read.restoring_agent.is_some();
                let zoom = ui_read.camera.zoom;
                drop(ui_read);
                let (last_x, last_y) = {
                    let p = pointer.peek();
                    (p.last_mouse_x, p.last_mouse_y)
                };

                if creating {
                    // Track cursor for the ghost preview.
                    let mut p = pointer.write();
                    p.last_mouse_x = mx;
                    p.last_mouse_y = my;
                } else if panning {
                    let dx = mx - last_x;
                    let dy = my - last_y;
                    let mut ui_w = ui.write();
                    ui_w.camera.x += dx;
                    ui_w.camera.y += dy;
                    // Mirror onto the parallax tracker so the backdrop ring
                    // band + starfield follow the pan. Zoom intentionally
                    // doesn't touch this — that's how the backdrop stays
                    // still when the user scrolls to zoom.
                    ui_w.parallax_pan.0 += dx;
                    ui_w.parallax_pan.1 += dy;
                    ui_w.camera_anim_id = None;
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
                                pinned: true,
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
                if !panning && !creating {
                    let now = js_sys::Date::now();
                    if now - last_cursor_send() >= 33.0 {
                        let cam = ui.read().camera.clone();
                        let (wx, wy) = cam.screen_to_world(mx, my);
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

                // Restore-placement: an armed terminated agent is dropped at the
                // click coordinate. We place + open the panel optimistically,
                // then fire the restore call and roll back on failure (e.g. the
                // name was reclaimed by a live agent). The `agent.restored` SSE
                // echo is idempotent against this optimistic node.
                if let Some(draft) = ui_w.restoring_agent.take() {
                    let el = evt.element_coordinates();
                    let (wx, wy) = ui_w.camera.screen_to_world(el.x, el.y);
                    drop(ui_w);

                    let RestoreDraft { id, title, role } = draft;
                    let mut node = AgentNode::new(id.clone(), title, role, None, None);
                    node.status = AgentStatus::Idle;
                    graph.write().nodes.insert(id.clone(), node);
                    positions.write().insert(
                        id.clone(),
                        Position { x: wx, y: wy, pinned: true, ..Default::default() },
                    );
                    sim.write().running = true;
                    {
                        let mut ui_w2 = ui.write();
                        ui_w2.card_mut(&id).tab = Some("chat".to_string());
                        ui_w2.selected_node = Some(id.clone());
                        ui_w2.agent_panel_open = true;
                    }

                    let mut graph_c = graph;
                    let mut positions_c = positions;
                    let mut ui_c = ui;
                    let mut toasts_c = toasts;
                    wasm_bindgen_futures::spawn_local(async move {
                        if let Err(e) = crate::net::api::restore_agent(&id).await {
                            // Roll back the optimistic node — the agent stays
                            // terminated server-side.
                            graph_c.write().nodes.remove(&id);
                            positions_c.write().positions.remove(&id);
                            {
                                let mut ui_w = ui_c.write();
                                // Undo the optimistic panel-open: drop the stale
                                // per-node card and, if this agent was the
                                // selection, deselect + close the panel so no
                                // empty chat lingers for the removed node.
                                ui_w.cards.remove(&id);
                                if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                    ui_w.selected_node = None;
                                    ui_w.agent_panel_open = false;
                                }
                            }
                            let msg = if e.contains("name_collision") {
                                "Can't restore — a live agent now has that name. Rename it first."
                                    .to_string()
                            } else if e.contains("agent_cap_reached") {
                                "Agent cap reached — terminate an agent to make room.".to_string()
                            } else {
                                format!("Restore failed: {e}")
                            };
                            toasts_c.write().push(ToastKind::Error, msg);
                        }
                    });
                    return;
                }

                // Node creation from sidebar drag (agents only — effect/trigger
                // node creation is retired; the sidebar exposes only agents).
                if let Some(_node_type_id) = ui_w.creating_node.take() {
                    let el = evt.element_coordinates();
                    let (wx, wy) = ui_w.camera.screen_to_world(el.x, el.y);
                    let num = ui_w.next_node_number;
                    ui_w.next_node_number += 1;
                    drop(ui_w);

                    let local_id = format!("local-{num}");

                    // Empty title — user types a name and commits with Enter
                    // (or the debounced save fires). Agent is not created in
                    // Saturn until the user commits a name.
                    let node = AgentNode::new(
                        local_id.clone(), String::new(), None, None, None,
                    );
                    graph.write().nodes.insert(local_id.clone(), node);
                    positions.write().insert(
                        local_id.clone(),
                        Position { x: wx, y: wy, pinned: true, ..Default::default() },
                    );
                    sim.write().running = true;
                    // Open the agent panel so the user lands directly in the
                    // chat/config view of the agent they just created — matches
                    // NodesPanel's selection behavior so the two creation paths
                    // converge on the same end state.
                    let mut ui_w2 = ui.write();
                    // Land on Chat with the header name editor focused; the
                    // composer stays greyed until the draft is named + saved.
                    ui_w2.card_mut(&local_id).tab = Some("chat".to_string());
                    ui_w2.focus_name_edit = Some(local_id.clone());
                    ui_w2.selected_node = Some(local_id);
                    ui_w2.agent_panel_open = true;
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
                            pinned: false,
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

            // Mouse leave: stop in-progress pan/drag. `creating_node` (set by
            // the floating + button or future drag-from-launcher) is NOT
            // cleared here — the user often arms placement, then sweeps the
            // cursor off the canvas to dismiss a tooltip or reach the toolbar.
            // The intent persists across that; Esc + the button's own
            // toggle-off are the cancellation paths.
            onmouseleave: move |_| {
                let mut ui_w = ui.write();
                ui_w.panning = false;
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
                // The canvas SVG owns wheel for camera zoom; there is nothing
                // native to scroll inside it. Without this, a trackpad pinch
                // (ctrl+wheel) past the zoom cap falls through to the browser's
                // native ctrl+wheel page-zoom, growing the whole interface.
                evt.prevent_default();

                let delta = evt.delta();
                let zoom_factor = if delta.strip_units().y > 0.0 { 0.9 } else { 1.1 };

                let coords = evt.page_coordinates();
                let mx = coords.x;
                let my = coords.y;

                let mut ui_w = ui.write();
                let old_zoom = ui_w.camera.zoom;
                let new_zoom = clamp_zoom(old_zoom * zoom_factor);

                ui_w.camera.x = mx - (mx - ui_w.camera.x) * (new_zoom / old_zoom);
                ui_w.camera.y = my - (my - ui_w.camera.y) * (new_zoom / old_zoom);
                ui_w.camera.zoom = new_zoom;
                ui_w.camera_anim_id = None;
            },

            // Saturn chart backdrop, all viewport-anchored. Starfield sits
            // between the gradient/dot stack and the ring band — slower
            // parallax than the rings so they read as deeper background.
            BackdropDefs {}
            ViewportBackdrop {}
            ViewportStarfield {}
            ViewportRingBand {}

            // Camera transform group — only the network itself zooms/pans
            // at full rate; everything behind it parallaxes (or sits still).
            g {
                transform: "{transform}",
                GraphLayer {}
            }
        }
    }
}

fn cursor(ui: &UiState) -> &'static str {
    if ui.creating_node.is_some() || ui.restoring_agent.is_some() {
        "crosshair"
    } else if ui.dragging_node.is_some() || ui.panning {
        "grabbing"
    } else {
        "grab"
    }
}

/// Clamp a camera zoom level to the supported range. Floor 0.5× keeps the
/// graph readable on zoom-out; the 5× ceiling is the in-canvas cap that the
/// onwheel handler enforces in place of native browser page-zoom.
fn clamp_zoom(z: f64) -> f64 {
    z.clamp(0.5, 5.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_zoom_saturates_at_ceiling() {
        assert_eq!(clamp_zoom(4.9 * 2.0), 5.0);
    }

    #[test]
    fn clamp_zoom_saturates_at_floor() {
        assert_eq!(clamp_zoom(0.6 * 0.5), 0.5);
    }

    #[test]
    fn clamp_zoom_passes_mid_range_through() {
        assert_eq!(clamp_zoom(2.0), 2.0);
    }
}
