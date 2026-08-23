//! Bottom-right minimap: every node as a 2px status-colored dot in
//! world-space normalized to the thumbnail's bbox, with a 1px gold rect
//! marking the viewport. Click inside to pan the main camera there.
//!
//! Empty graph renders the chrome only — no dots or viewport rect.

use dioxus::prelude::*;

use crate::components::agent_panel::{effective_panel_width, viewport_width};
use crate::helpers::camera_anim::animate_camera_to;
use crate::helpers::color::node_fill;
use crate::models::{AgentPanelWidth, AgentStatus, Camera, GraphState, NodePositions, UiState};

const THUMB_W: f64 = 160.0;
const THUMB_H: f64 = 120.0;
const PADDING: f64 = 12.0;
const THUMB_MARGIN: f64 = 16.0;

/// Right-inset (px) so the open agent drawer doesn't cover the minimap.
fn minimap_right_offset(drawer_shown: bool, panel_width: f64) -> f64 {
    if drawer_shown {
        panel_width
    } else {
        0.0
    }
}

#[component]
pub fn Thumbnail() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let panel_width = use_context::<Signal<AgentPanelWidth>>();

    // Opt-in via Settings; guard sits after hooks so hook order stays stable.
    if !ui.read().show_minimap {
        return rsx! {};
    }

    let ui_r = ui.read();
    let cam = ui_r.camera.clone();
    let panel_open = ui_r.agent_panel_open;
    let selected = ui_r.selected_node.clone();
    drop(ui_r);

    // drawer_shown decided in same borrow; mirrors RightDrawer's check.
    let g = graph.read();
    let drawer_shown = panel_open && selected.as_ref().is_some_and(|id| g.nodes.contains_key(id));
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

    // Slides left by drawer width while showing; `right` transition matches it.
    let panel_w = effective_panel_width(panel_width.read().0, viewport_width());
    let right_px = THUMB_MARGIN + minimap_right_offset(drawer_shown, panel_w);

    // Viewport in world coords; canvas size from DOM (resize-safe), else 1000x700.
    let (canvas_w, canvas_h) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.width(), rect.height())
        })
        .unwrap_or((1000.0, 700.0));
    let vw0 = -cam.x / cam.zoom;
    let vh0 = -cam.y / cam.zoom;
    let vw1 = vw0 + canvas_w / cam.zoom;
    let vh1 = vh0 + canvas_h / cam.zoom;

    // Include viewport in bbox so panning far away doesn't hide the gold rect.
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
    // Inflate bbox so points sit comfortably inside the frame.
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

    // Uniform scale preserves aspect; centers content in the padded inner box.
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
    // Inverse of world_to_thumb, used by click-to-pan.
    let thumb_to_world = move |tx: f64, ty: f64| -> (f64, f64) {
        let wx = (tx - offset_x) / scale + min_x;
        let wy = (ty - offset_y) / scale + min_y;
        (wx, wy)
    };

    let (rx, ry) = world_to_thumb(vw0, vh0);
    let (rx1, ry1) = world_to_thumb(vw1, vh1);
    let rect_w = (rx1 - rx).max(2.0);
    let rect_h = (ry1 - ry).max(2.0);

    let on_pan_click = move |evt: Event<MouseData>| {
        let coords = evt.element_coordinates();
        let (wx, wy) = thumb_to_world(coords.x, coords.y);
        let zoom = ui.read().camera.zoom;
        let target = Camera {
            x: canvas_w / 2.0 - wx * zoom,
            y: canvas_h / 2.0 - wy * zoom,
            zoom,
        };
        animate_camera_to(ui, target, 300.0);
    };

    rsx! {
        div {
            // role="img" not "button": no keyboard handler wired (honest affordance).
            // Keyboard users pan via the agent launcher/nodes panel.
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

                // Viewport rect — drawn first so dots overlay it.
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

#[cfg(test)]
mod tests {
    use super::minimap_right_offset;

    #[test]
    fn no_offset_when_drawer_closed() {
        assert_eq!(minimap_right_offset(false, 420.0), 0.0);
    }

    #[test]
    fn offset_is_drawer_width_when_open() {
        assert_eq!(minimap_right_offset(true, 420.0), 420.0);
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
