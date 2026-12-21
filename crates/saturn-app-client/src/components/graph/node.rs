use dioxus::prelude::*;

use crate::helpers::color::node_fill;
use crate::models::{
    AgentStatus, BoxSelectState, CameraState, NodePositions, PointerState, UiState,
};

/// Visible dot radius; the crosshair and ring radii below scale with it.
pub const NODE_RADIUS: f64 = 10.5;
/// Invisible click/drag target, wider than the dot.
pub const HIT_RADIUS: f64 = 27.0;

const CROSSHAIR_INNER_R: f64 = 24.0;
const CROSSHAIR_OUTER_R: f64 = 42.0;
const CROSSHAIR_TICK_INNER: f64 = 33.0;
const CROSSHAIR_TICK_OUTER: f64 = 48.0;
const SATURN_AMBER: &str = "#e89a3c";
const REMOTE_FOCUS_R: f64 = 57.0;

#[component]
pub fn NodeCircle(
    id: String,
    title: String,
    status: AgentStatus,
    inbox_count: u32,
    selected: bool,
    compacting: bool,
    interrupted: bool,
    has_pending_question: bool,
    remote_focus: Option<String>,
    is_ephemeral: bool,
    box_selected: bool,
    avatar: Option<(String, bool)>,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut cam = use_context::<Signal<CameraState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();
    let mut box_select = use_context::<Signal<BoxSelectState>>();

    let fill = node_fill(&status);

    // An empty href would make the always-rendered <image> fetch the page URL.
    const TRANSPARENT_PX: &str =
        "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    let avatar_opacity = if avatar.is_some() { "1" } else { "0" };
    let avatar_href = avatar
        .as_ref()
        .map(|(path, _)| crate::helpers::files::upload_url(path))
        .unwrap_or_else(|| TRANSPARENT_PX.to_string());
    let avatar_filter = match &avatar {
        Some((_, true)) => format!("filter: {};", crate::helpers::color::INHERITED_AVATAR_TINT),
        _ => String::new(),
    };

    // Forks are smaller and dimmer, orbit their parent and take no drag.
    let radius = if is_ephemeral {
        NODE_RADIUS * 0.5
    } else {
        NODE_RADIUS
    };
    let hit_radius = if is_ephemeral {
        HIT_RADIUS * 0.7
    } else {
        HIT_RADIUS
    };
    let opacity = if matches!(status, AgentStatus::Terminated) {
        "0.4"
    } else if is_ephemeral {
        "0.6"
    } else {
        "1.0"
    };

    let is_executing = matches!(status, AgentStatus::Executing);
    let is_reconnecting = matches!(status, AgentStatus::Reconnecting);

    // Ring priority: interrupted > compacting > question > executing > reconnecting.
    let (status_stroke, status_class, status_r) = if interrupted {
        (Some("#ff9a3c"), "compaction-ring", 21.0_f64)
    } else if compacting {
        (Some("#b8772a"), "compaction-ring", 21.0_f64)
    } else if has_pending_question {
        (Some("#d4a857"), "glow-ring", 21.0_f64)
    } else if is_executing {
        (Some(SATURN_AMBER), "saturn-pulse", 13.0_f64) // r overridden by keyframe
    } else if is_reconnecting {
        (Some("#d4a857"), "compaction-ring", 21.0_f64)
    } else {
        (None, "", 0.0_f64)
    };

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    let tooltip = format!("{title} | {} | inbox: {}", status.label(), inbox_count);

    // Inbox badge NE of the node, in absolute pixels.
    const BADGE_R: f64 = 7.0;
    const BADGE_X: f64 = 11.0;
    const BADGE_Y: f64 = -11.0;
    const BADGE_FONT_SIZE: f64 = 9.0;
    let badge_text_y = BADGE_Y + BADGE_FONT_SIZE * 0.39;

    // Selected labels clear the crosshair's N tick.
    let label_y = if selected {
        -(CROSSHAIR_TICK_OUTER + 6.0)
    } else {
        -(radius + 12.0)
    };

    let box_ring_opacity = if box_selected { "0.75" } else { "0" };

    rsx! {
        g {
            opacity: "{opacity}",

            // Decorations are always rendered and opacity-toggled: conditional
            // inserts crash Dioxus 0.7 diffing on rapid re-renders.
            {
                let visible = status_stroke.is_some();
                let stroke = status_stroke.unwrap_or("none");
                let op = if visible { "1" } else { "0" };
                // glow-ring loops only if dashoffset wraps at -circumference.
                let circumference = 2.0 * std::f64::consts::PI * status_r;
                let dasharray = if status_class.is_empty() {
                    "none".to_string()
                } else {
                    format!("{:.3} {:.3}", circumference * 0.25, circumference * 0.75)
                };
                let style_inline = if status_class == "glow-ring" {
                    format!("--glow-cycle: {circumference:.3}px;")
                } else {
                    String::new()
                };
                rsx! {
                    circle {
                        cx: "0",
                        cy: "0",
                        r: "{status_r}",
                        fill: "none",
                        stroke: "{stroke}",
                        stroke_width: "1.5",
                        stroke_dasharray: "{dasharray}",
                        class: "{status_class}",
                        style: "{style_inline}",
                        opacity: "{op}",
                        pointer_events: "none",
                    }
                }
            }

            {
                let op_solid = if selected { "0.75" } else { "0" };
                let op_dashed = if selected { "0.55" } else { "0" };
                let op_tick = if selected { "0.55" } else { "0" };
                let (tin, tout) = (CROSSHAIR_TICK_INNER, CROSSHAIR_TICK_OUTER);
                // N, S, E, W as (x1, y1, x2, y2).
                let ticks = [
                    (0.0, -tin, 0.0, -tout),
                    (0.0, tin, 0.0, tout),
                    (tin, 0.0, tout, 0.0),
                    (-tin, 0.0, -tout, 0.0),
                ];
                rsx! {
                    circle {
                        cx: "0", cy: "0",
                        r: "{CROSSHAIR_INNER_R}",
                        fill: "none",
                        stroke: "{SATURN_AMBER}",
                        stroke_width: "1.2",
                        opacity: "{op_solid}",
                        pointer_events: "none",
                    }
                    circle {
                        cx: "0", cy: "0",
                        r: "{CROSSHAIR_OUTER_R}",
                        fill: "none",
                        stroke: "{SATURN_AMBER}",
                        stroke_width: "1",
                        stroke_dasharray: "2 3",
                        opacity: "{op_dashed}",
                        pointer_events: "none",
                    }
                    for (x1, y1, x2, y2) in ticks {
                        line {
                            x1: "{x1}", y1: "{y1}",
                            x2: "{x2}", y2: "{y2}",
                            stroke: "{SATURN_AMBER}", stroke_width: "1.2",
                            opacity: "{op_tick}", pointer_events: "none",
                        }
                    }
                }
            }

            // Box-select marker: the crosshair's inner ring alone.
            circle {
                cx: "0", cy: "0",
                r: "{CROSSHAIR_INNER_R}",
                fill: "none",
                stroke: "{SATURN_AMBER}",
                stroke_width: "1.2",
                opacity: "{box_ring_opacity}",
                pointer_events: "none",
            }

            // Remote-user focus ring, outside the crosshair.
            {
                let (focus_stroke, focus_opacity) = match &remote_focus {
                    Some(c) => (c.as_str(), "0.55"),
                    None => ("none", "0"),
                };
                rsx! {
                    circle {
                        cx: "0", cy: "0",
                        r: "{REMOTE_FOCUS_R}",
                        fill: "none",
                        stroke: "{focus_stroke}",
                        stroke_width: "1.5",
                        stroke_dasharray: "3 4",
                        opacity: "{focus_opacity}",
                        pointer_events: "none",
                    }
                }
            }
            {
                let ring_r = radius + 4.5;
                rsx! {
                    circle {
                        cx: "0",
                        cy: "0",
                        r: "{ring_r}",
                        fill: "none",
                        stroke: "#b8772a",
                        stroke_width: "1",
                        opacity: "0.55",
                        pointer_events: "none",
                    }
                }
            }

            circle {
                cx: "0",
                cy: "0",
                r: "{radius}",
                fill: "{fill}",
                pointer_events: "none",
            }

            // Avatar over the dot; the status color becomes a rim.
            defs {
                clipPath {
                    id: "avatar-clip-{id}",
                    circle { cx: "0", cy: "0", r: "{radius}" }
                }
            }
            image {
                href: "{avatar_href}",
                style: "{avatar_filter}",
                x: "{-radius}",
                y: "{-radius}",
                width: "{radius * 2.0}",
                height: "{radius * 2.0}",
                clip_path: "url(#avatar-clip-{id})",
                preserve_aspect_ratio: "xMidYMid slice",
                opacity: "{avatar_opacity}",
                pointer_events: "none",
            }
            circle {
                cx: "0",
                cy: "0",
                r: "{radius}",
                fill: "none",
                stroke: "{fill}",
                stroke_width: "1.5",
                opacity: "{avatar_opacity}",
                pointer_events: "none",
            }

            // Unpainted hit target that owns every input handler.
            circle {
                cx: "0",
                cy: "0",
                r: "{hit_radius}",
                fill: "none",
                pointer_events: "all",
                cursor: "pointer",
                onclick: move |evt| {
                    evt.stop_propagation();
                    let cam_r = cam.read();
                    let dx = evt.page_coordinates().x - cam_r.mouse_down_x;
                    let dy = evt.page_coordinates().y - cam_r.mouse_down_y;
                    let dist = (dx * dx + dy * dy).sqrt();
                    drop(cam_r);
                    if dist < 5.0 {
                        let mut ui_w = ui.write();
                        ui_w.selected_node = Some(node_id_click.clone());
                        ui_w.agent_panel_open = true;
                    }
                },
                oncontextmenu: {
                    let node_id_ctx = id.clone();
                    let is_terminated = matches!(status, AgentStatus::Terminated);
                    move |evt| {
                        evt.prevent_default();
                        evt.stop_propagation();
                        if is_ephemeral || is_terminated {
                            return;
                        }
                        let mut u = ui.write();
                        u.selected_node = Some(node_id_ctx.clone());
                        u.agent_panel_open = true;
                        u.card_mut(&node_id_ctx).tab = Some("asked".to_string());
                    }
                },
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    // The canvas never sees this mousedown, so dismiss here.
                    if !box_select.peek().is_inactive() {
                        box_select.write().begin_node_drag(&node_id_down);
                    }
                    if is_ephemeral {
                        return;
                    }
                    let prev_pinned = ui.read().pinned_node.clone();
                    if let Some(ref prev_id) = prev_pinned {
                        if prev_id != &node_id_down {
                            if let Some(pos) = positions.write().positions.get_mut(prev_id) {
                                pos.pinned = false;
                            }
                        }
                    }
                    let coords = evt.page_coordinates();
                    {
                        let mut cam_w = cam.write();
                        cam_w.mouse_down_x = coords.x;
                        cam_w.mouse_down_y = coords.y;
                    }
                    let mut ui_w = ui.write();
                    ui_w.dragging_node = Some(node_id_down.clone());
                    ui_w.pinned_node = Some(node_id_down.clone());
                    drop(ui_w);
                    let client = evt.client_coordinates();
                    if let Some((ex, ey)) =
                        crate::helpers::dom::client_to_canvas(client.x, client.y)
                    {
                        let mut p = pointer.write();
                        p.last_mouse_x = ex;
                        p.last_mouse_y = ey;
                    }
                },
                title { "{tooltip}" }
            }

            {
                let label_opacity = if is_ephemeral { "0" } else { "1" };
                let (label_color, label_size, label_weight) = if selected {
                    (SATURN_AMBER, "11", "600")
                } else if is_executing || is_reconnecting {
                    ("#ede4c8", "9", "500")
                } else {
                    ("#7c8699", "9", "400")
                };
                let label_text = if selected { title.to_uppercase() } else { title.clone() };
                rsx! {
                    text {
                        x: "0",
                        // translateY, not `y`: SVG attribute diffs don't transition.
                        y: "0",
                        text_anchor: "middle",
                        fill: "{label_color}",
                        font_size: "{label_size}",
                        font_weight: "{label_weight}",
                        font_family: "'JetBrains Mono', ui-monospace, monospace",
                        letter_spacing: "0.08em",
                        class: "node-label",
                        opacity: "{label_opacity}",
                        pointer_events: "none",
                        style: "transform: translateY({label_y}px); transition: transform 200ms cubic-bezier(0.2, 0.7, 0.3, 1);",
                        "{label_text}"
                    }
                }
            }

            {
                let badge_opacity = if inbox_count > 0 { "1" } else { "0" };
                rsx! {
                    circle {
                        cx: "{BADGE_X}",
                        cy: "{BADGE_Y}",
                        r: "{BADGE_R}",
                        fill: "#ff9a3c",
                        opacity: "{badge_opacity}",
                        pointer_events: "none",
                    }
                    text {
                        x: "{BADGE_X}",
                        y: "{badge_text_y}",
                        text_anchor: "middle",
                        fill: "#0a0d12",
                        font_size: "{BADGE_FONT_SIZE}",
                        font_weight: "700",
                        font_family: "'JetBrains Mono', ui-monospace, monospace",
                        class: "node-label",
                        opacity: "{badge_opacity}",
                        pointer_events: "none",
                        "{inbox_count}"
                    }
                }
            }
        }
    }
}
