use dioxus::prelude::*;

use crate::models::{Connection, GraphState, NodeCategory, NodePositions, PointerState, UiState};

pub const EFFECT_WIDTH: f64 = 44.0;
pub const EFFECT_HEIGHT: f64 = 32.0;
pub const EFFECT_RX: f64 = 6.0;

#[component]
pub fn EffectNodeRect(
    id: String,
    title: String,
    selected: bool,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();

    let (x, y) = positions.read().xy(&id).unwrap_or((0.0, 0.0));

    let half_w = EFFECT_WIDTH / 2.0;
    let half_h = EFFECT_HEIGHT / 2.0;
    let stroke_width = if selected { "2.5" } else { "1.5" };

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    let tooltip = format!("{title} | http effect");

    let is_dragging = ui.read().dragging_node.as_deref() == Some(id.as_str());
    let transition = if is_dragging { "transition: none;" } else { "transition: transform 50ms linear;" };

    rsx! {
        g {
            style: "{transition}",
            transform: "translate({x}, {y})",

            // Rounded rect body
            rect {
                x: "{-half_w}",
                y: "{-half_h}",
                width: "{EFFECT_WIDTH}",
                height: "{EFFECT_HEIGHT}",
                rx: "{EFFECT_RX}",
                fill: "#1a1025",
                stroke: "#8b5cf6",
                stroke_width: "{stroke_width}",
                cursor: "pointer",
                onclick: move |evt| {
                    evt.stop_propagation();
                    let ui_r = ui.read();
                    let dx = evt.page_coordinates().x - ui_r.mouse_down_x;
                    let dy = evt.page_coordinates().y - ui_r.mouse_down_y;
                    let dist = (dx * dx + dy * dy).sqrt();
                    drop(ui_r);
                    if dist < 5.0 {
                        let mut ui_w = ui.write();
                        if ui_w.pinned_cards.contains(&node_id_click) {
                            // Already pinned — no-op
                        } else if ui_w.selected_node.as_deref() == Some(node_id_click.as_str()) {
                            ui_w.selected_node = None;
                        } else {
                            ui_w.selected_node = Some(node_id_click.clone());
                        }
                    }
                },
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    let coords = evt.page_coordinates();
                    let mut ui_w = ui.write();
                    ui_w.dragging_node = Some(node_id_down.clone());
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                    drop(ui_w);
                    let mut p = pointer.write();
                    p.last_mouse_x = coords.x;
                    p.last_mouse_y = coords.y;
                },
                title { "{tooltip}" }
            }

            // Port circles
            {
                let ports = NodeCategory::Effect.ports();
                let connecting = ui.read().connecting_from.clone();
                rsx! {
                    for port in ports.iter() {
                        {
                            let (px, py) = effect_port_position_local(port.id);
                            let port_id = port.id;
                            let port_kind = port.kind;
                            let node_id_port_down = id.clone();
                            let node_id_port_up = id.clone();

                            let (port_fill, port_r, port_stroke_w) = if let Some((ref from_node, from_port_id)) = connecting {
                                if from_node == &id && from_port_id == port_id {
                                    (port_kind.color(), 6.0, 2.0)
                                } else {
                                    let from_kind = crate::models::find_port_kind(from_port_id);
                                    let valid_target = from_node != &id
                                        && from_kind.is_some_and(|fk| fk.can_connect_either(port_kind));
                                    if valid_target {
                                        (port_kind.color(), 6.0, 2.0)
                                    } else {
                                        ("#1e293b", 4.0, 1.0)
                                    }
                                }
                            } else {
                                ("#1a1025", 4.0, 1.5)
                            };

                            rsx! {
                                circle {
                                    cx: "{px}",
                                    cy: "{py}",
                                    r: "{port_r}",
                                    fill: "{port_fill}",
                                    stroke: port_kind.color(),
                                    stroke_width: "{port_stroke_w}",
                                    cursor: "crosshair",
                                    onmousedown: move |evt| {
                                        evt.stop_propagation();
                                        ui.write().connecting_from = Some((node_id_port_down.clone(), port_id));
                                    },
                                    onmouseup: move |evt| {
                                        evt.stop_propagation();
                                        let mut ui_w = ui.write();
                                        if let Some((drag_node, drag_port_id)) = ui_w.connecting_from.take() {
                                            let drag_kind = crate::models::find_port_kind(drag_port_id);
                                            let valid = drag_node != node_id_port_up
                                                && drag_kind.is_some_and(|dk| dk.can_connect_either(port_kind));
                                            if valid {
                                                let (from_node, from_port, to_node, to_port) =
                                                    if drag_kind.is_some_and(|dk| dk.can_connect_to(port_kind)) {
                                                        (drag_node, drag_port_id, node_id_port_up.clone(), port_id)
                                                    } else {
                                                        (node_id_port_up.clone(), port_id, drag_node, drag_port_id)
                                                    };
                                                drop(ui_w);
                                                let mut g = graph.write();
                                                let duplicate = g.connections.iter().any(|c| {
                                                    c.from_node == from_node && c.from_port == from_port
                                                        && c.to_node == to_node && c.to_port == to_port
                                                });
                                                if !duplicate {
                                                    let conn_id = format!("conn-{}", g.connections.len() + 1);
                                                    g.connections.push(Connection {
                                                        id: conn_id.clone(),
                                                        from_node: from_node.clone(),
                                                        from_port,
                                                        to_node: to_node.clone(),
                                                        to_port,
                                                    });
                                                    drop(g);
                                                    // All user-drawn connections are tool connections (agent→effect)
                                                    let a = from_node;
                                                    let e = to_node;
                                                    let cid = conn_id;
                                                    wasm_bindgen_futures::spawn_local(async move {
                                                        if let Err(err) = crate::net::api::connect_effect(&a, &e).await {
                                                            web_sys::console::warn_1(&format!("[connect_effect] {err}").into());
                                                            graph.write().connections.retain(|c| c.id != cid);
                                                        }
                                                    });
                                                }
                                            }
                                        }
                                    },
                                }
                            }
                        }
                    }
                }
            }

            // Title label below
            text {
                x: "0",
                y: "{half_h + 14.0}",
                text_anchor: "middle",
                fill: "#94a3b8",
                font_size: "11",
                class: "node-label",
                "{title}"
            }
        }
    }
}

/// Port position for effect nodes in local coordinates (origin at node center).
fn effect_port_position_local(port_id: &str) -> (f64, f64) {
    match port_id {
        "tool-in" => (0.0, -EFFECT_HEIGHT / 2.0),
        _ => (0.0, 0.0),
    }
}

/// Port position for effect nodes in world coordinates (used by connection lines).
pub fn effect_port_position(node_x: f64, node_y: f64, port_id: &str) -> (f64, f64) {
    let (lx, ly) = effect_port_position_local(port_id);
    (node_x + lx, node_y + ly)
}
