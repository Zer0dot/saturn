use dioxus::prelude::*;

use crate::components::graph::GraphLayer;
use crate::models::{GraphState, SimState, UiState};

/// SVG canvas with pan/zoom. Full viewport between toolbar and status bar.
#[component]
pub fn Canvas() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();
    let mut sim = use_context::<Signal<SimState>>();

    let camera = ui.read().camera.clone();
    let transform = format!("translate({},{}) scale({})", camera.x, camera.y, camera.zoom);
    let cur = cursor(&ui.read());

    rsx! {
        svg {
            class: "flex-1 w-full bg-gray-950",
            style: "min-height: 0; cursor: {cur};",

            // Pan: mousedown on empty space
            onmousedown: move |evt| {
                let ui_read = ui.read();
                if ui_read.dragging_node.is_none() {
                    drop(ui_read);
                    let coords = evt.page_coordinates();
                    let mut ui_w = ui.write();
                    ui_w.panning = true;
                    ui_w.last_mouse_x = coords.x;
                    ui_w.last_mouse_y = coords.y;
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                }
            },

            // Mousemove: handle pan or node drag
            onmousemove: move |evt| {
                let coords = evt.page_coordinates();
                let mx = coords.x;
                let my = coords.y;

                let ui_read = ui.read();
                let panning = ui_read.panning;
                let dragging = ui_read.dragging_node.clone();
                let last_x = ui_read.last_mouse_x;
                let last_y = ui_read.last_mouse_y;
                let zoom = ui_read.camera.zoom;
                drop(ui_read);

                let dx = mx - last_x;
                let dy = my - last_y;

                if panning {
                    let mut ui_w = ui.write();
                    ui_w.camera.x += dx;
                    ui_w.camera.y += dy;
                    ui_w.last_mouse_x = mx;
                    ui_w.last_mouse_y = my;
                } else if let Some(node_id) = dragging {
                    let world_dx = dx / zoom;
                    let world_dy = dy / zoom;
                    let mut graph_w = graph.write();
                    if let Some(node) = graph_w.nodes.get_mut(&node_id) {
                        node.x += world_dx;
                        node.y += world_dy;
                        node.vx = 0.0;
                        node.vy = 0.0;
                        node.pinned = true;
                    }
                    drop(graph_w);
                    let mut ui_w = ui.write();
                    ui_w.last_mouse_x = mx;
                    ui_w.last_mouse_y = my;
                    sim.write().running = true;
                }
            },

            // Mouseup: stop pan or drag
            onmouseup: move |evt| {
                let mut ui_w = ui.write();
                if ui_w.dragging_node.is_some() {
                    let node_id = ui_w.dragging_node.take().unwrap();
                    drop(ui_w);
                    let mut graph_w = graph.write();
                    if let Some(node) = graph_w.nodes.get_mut(&node_id) {
                        node.vx = 0.0;
                        node.vy = 0.0;
                    }
                } else {
                    let down_x = ui_w.mouse_down_x;
                    let down_y = ui_w.mouse_down_y;
                    ui_w.panning = false;
                    drop(ui_w);
                    // Close card if this was a clean click on empty space (not a pan)
                    let coords = evt.page_coordinates();
                    let dx = coords.x - down_x;
                    let dy = coords.y - down_y;
                    if (dx * dx + dy * dy).sqrt() < 5.0 {
                        ui.write().selected_node = None;
                    }
                }
            },

            // Mouse leave: stop interactions
            onmouseleave: move |_| {
                let mut ui_w = ui.write();
                ui_w.panning = false;
                let drag_id = ui_w.dragging_node.take();
                drop(ui_w);
                if let Some(id) = drag_id {
                    let mut graph_w = graph.write();
                    if let Some(node) = graph_w.nodes.get_mut(&id) {
                        node.vx = 0.0;
                        node.vy = 0.0;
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
    if ui.dragging_node.is_some() || ui.panning {
        "grabbing"
    } else {
        "grab"
    }
}
