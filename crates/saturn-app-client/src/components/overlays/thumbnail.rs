//! Bottom-right minimap: status-colored node dots plus a gold viewport rect,
//! fitted to their joint bbox. Clicking pans the main camera there.

use dioxus::prelude::*;

use crate::components::agent_panel::{drawer_inset, viewport_width};
use crate::components::canvas::{camera_centered_on, canvas_size};
use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::color::node_fill;
use crate::models::{
    AgentPanelWidth, AgentStatus, CameraState, GraphState, NodePositions, UiState,
};

const THUMB_W: f64 = 160.0;
pub(super) const THUMB_H: f64 = 120.0;
const PADDING: f64 = 12.0;
pub(super) const THUMB_MARGIN: f64 = 16.0;

#[component]
pub fn Thumbnail() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let cam_state = use_context::<Signal<CameraState>>();
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let panel_width = use_context::<Signal<AgentPanelWidth>>();

    if !ui.read().show_minimap {
        return rsx! {};
    }

    let ui_r = ui.read();
    let cam = cam_state.read().camera.clone();
    let g = graph.read();
    let right_px = THUMB_MARGIN + drawer_inset(&ui_r, &g, panel_width.read().0, viewport_width());
    drop(ui_r);
    let pos_r = positions.read();
    let mut nodes: Vec<(String, f64, f64, AgentStatus)> = Vec::new();
    for n in g.nodes.values() {
        if n.is_ephemeral() {
            continue;
        }
        if let Some(p) = pos_r.positions.get(&n.id) {
            nodes.push((n.id.clone(), p.x, p.y, n.status.clone()));
        }
    }
    drop(pos_r);
    drop(g);

    let (canvas_w, canvas_h) = canvas_size();
    let vw0 = -cam.x / cam.zoom;
    let vh0 = -cam.y / cam.zoom;
    let vw1 = vw0 + canvas_w / cam.zoom;
    let vh1 = vh0 + canvas_h / cam.zoom;

    // The viewport joins the bbox so its rect never leaves the frame.
    let mut min_x = vw0;
    let mut min_y = vh0;
    let mut max_x = vw1;
    let mut max_y = vh1;
    for (_, x, y, _) in &nodes {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    let bbox_w = (max_x - min_x).max(1.0);
    let bbox_h = (max_y - min_y).max(1.0);
    let inflate_x = bbox_w * 0.1;
    let inflate_y = bbox_h * 0.1;
    min_x -= inflate_x;
    min_y -= inflate_y;
    max_x += inflate_x;
    max_y += inflate_y;
    let bbox_w = max_x - min_x;
    let bbox_h = max_y - min_y;

    // Uniform scale, centered in the padded inner box.
    let inner_w = THUMB_W - PADDING * 2.0;
    let inner_h = THUMB_H - PADDING * 2.0;
    let scale = (inner_w / bbox_w).min(inner_h / bbox_h);
    let used_w = bbox_w * scale;
    let used_h = bbox_h * scale;
    let offset_x = PADDING + (inner_w - used_w) / 2.0;
    let offset_y = PADDING + (inner_h - used_h) / 2.0;

    let world_to_thumb = |wx: f64, wy: f64| -> (f64, f64) {
        let tx = offset_x + (wx - min_x) * scale;
        let ty = offset_y + (wy - min_y) * scale;
        (tx, ty)
    };

    let (rx, ry) = world_to_thumb(vw0, vh0);
    let (rx1, ry1) = world_to_thumb(vw1, vh1);
    let rect_w = (rx1 - rx).max(2.0);
    let rect_h = (ry1 - ry).max(2.0);

    let on_pan_click = move |evt: Event<MouseData>| {
        let coords = evt.element_coordinates();
        let wx = (coords.x - offset_x) / scale + min_x;
        let wy = (coords.y - offset_y) / scale + min_y;
        let target =
            camera_centered_on((canvas_w, canvas_h), (wx, wy), cam_state.peek().camera.zoom);
        animate_camera_to(cam_state, target, 300.0);
    };

    rsx! {
        div {
            // role="img": no keyboard handler; the launcher covers keyboard panning.
            class: "absolute pointer-events-auto",
            role: "img",
            aria_label: "Minimap of agents and current viewport",
            style: "bottom: 16px; right: {right_px}px; width: {THUMB_W}px; height: {THUMB_H}px; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid var(--border); border-radius: 2px; \
                    transition: right 200ms cubic-bezier(0.4, 0, 0.2, 1);",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            svg {
                width: "{THUMB_W}",
                height: "{THUMB_H}",
                view_box: "0 0 {THUMB_W} {THUMB_H}",
                style: "cursor: crosshair;",
                onclick: on_pan_click,

                rect {
                    x: "{rx}",
                    y: "{ry}",
                    width: "{rect_w}",
                    height: "{rect_h}",
                    fill: "rgba(212,168,87,0.10)",
                    stroke: "var(--gold)",
                    stroke_width: "1",
                    pointer_events: "none",
                }

                // ThumbDot must be direct for-loop child (key on invocation, not
                // block-wrapped) or Dioxus reconciles positionally, swapping colors.
                for (id, x, y, status) in nodes {
                    ThumbDot {
                        key: "{id}",
                        cx: offset_x + (x - min_x) * scale,
                        cy: offset_y + (y - min_y) * scale,
                        status,
                    }
                }
            }
        }
    }
}

#[component]
fn ThumbDot(cx: f64, cy: f64, status: AgentStatus) -> Element {
    let fill = node_fill(&status);
    rsx! {
        circle {
            cx: "{cx}",
            cy: "{cy}",
            r: "1.8",
            fill: "{fill}",
            pointer_events: "none",
        }
    }
}
