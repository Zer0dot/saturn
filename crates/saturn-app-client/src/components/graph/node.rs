use dioxus::prelude::*;

use crate::helpers::color::node_fill;
use crate::models::{AgentStatus, BoxSelectState, NodePositions, PointerState, UiState};

/// Node visible radius, tuned for legibility and click precision; crosshair/
/// pulse/focus geometry below scales in lockstep.
pub const NODE_RADIUS: f64 = 10.5;
/// Invisible click/drag hit target, wider than the dot for forgiving precision.
pub const HIT_RADIUS: f64 = 27.0;

// Crosshair geometry, scaled in lockstep with NODE_RADIUS (all nodes same size).
const CROSSHAIR_INNER_R: f64 = 24.0;
const CROSSHAIR_OUTER_R: f64 = 42.0;
const CROSSHAIR_TICK_INNER: f64 = 33.0;
const CROSSHAIR_TICK_OUTER: f64 = 48.0;
const SATURN_AMBER: &str = "#e89a3c";

// Sits outside the crosshair so both can coexist.
const REMOTE_FOCUS_R: f64 = 57.0;

#[component]
pub fn NodeCircle(
    id: String,
    title: String,
    status: AgentStatus,
    workstream: Option<String>,
    inbox_count: u32,
    selected: bool,
    compacting: bool,
    interrupted: bool,
    has_pending_question: bool,
    remote_focus: Option<String>,
    current_user_color: Option<String>,
    is_ephemeral: bool,
    box_selected: bool,
    in_drag_group: bool,
    avatar: Option<(String, bool)>,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();
    let mut box_select = use_context::<Signal<BoxSelectState>>();

    // Position lives in its own signal so AgentPanel/HistoryView (subscribed
    // to `graph` only) don't re-render at 60Hz during drag or sim tick.
    let (x, y) = positions.read().xy(&id).unwrap_or((0.0, 0.0));

    let fill = node_fill(&status);
    // workstream/current_user_color intentionally unused; kept for prop API.
    let _ = (workstream, &current_user_color);

    // Always-rendered <image> needs a real href when unset: "" would make the
    // browser fetch the page URL itself.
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

    // Ephemeral forks render smaller + dimmer as transient probes; positioned
    // by `sim::update_orbits` around their parent, no drag/right-click.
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

    // Status ring priority: interrupted > compacting > pending_question >
    // executing > reconnecting. Each state uses a distinct animation class to
    // stay visually distinct; reconnecting reuses compaction-ring's slower
    // opacity pulse to read as "trying, degraded" vs executing's radar ping.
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

    // No CSS transition while locally dragged (handle or group member): the
    // per-mousemove transform churn starves the transition and the dot freezes.
    let is_dragging = ui.read().dragging_node.as_deref() == Some(id.as_str());
    let transition = if is_dragging || in_drag_group {
        "transition: none;"
    } else {
        "transition: transform 50ms linear;"
    };

    // Inbox badge in absolute pixels (radius-relative would be illegible), NE of node.
    const BADGE_R: f64 = 7.0;
    const BADGE_X: f64 = 11.0;
    const BADGE_Y: f64 = -11.0;
    const BADGE_FONT_SIZE: f64 = 9.0;
    let badge_text_y = BADGE_Y + BADGE_FONT_SIZE * 0.39;

    // Unselected: label just above the node; selected: above the whole
    // crosshair so it doesn't clash with the N tick. CSS-transitioned.
    let label_y = if selected {
        -(CROSSHAIR_TICK_OUTER + 6.0)
    } else {
        -(radius + 12.0)
    };

    // Pre-negated: Dioxus rsx attributes reject a `-{expr}` format prefix.
    let tick_in_neg = -CROSSHAIR_TICK_INNER;
    let tick_out_neg = -CROSSHAIR_TICK_OUTER;

    let box_ring_opacity = if box_selected { "0.75" } else { "0" };

    rsx! {
        g {
            style: "{transition}",
            transform: "translate({x}, {y})",
            opacity: "{opacity}",

            // (1) Status ring: `saturn-pulse` animates `r` via keyframes, others
            // animate opacity/dashoffset. Always-rendered + opacity-toggled — conditional
            // inserts crash Dioxus 0.7 diffing on rapid re-renders.
            {
                let visible = status_stroke.is_some();
                let stroke = status_stroke.unwrap_or("none");
                let op = if visible { "1" } else { "0" };
                // Dasharray has no pathLength normalization: as saturn-pulse grows r,
                // the fixed pattern wraps more (multi-arc burst). glow-ring needs
                // dashoffset wraparound at exactly -circumference (--glow-cycle) to loop.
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

            // (2) Selection crosshair — inner solid ring + outer dashed ring
            // + N/S/E/W ticks. Always-rendered + opacity-toggled.
            {
                let op_solid = if selected { "0.75" } else { "0" };
                let op_dashed = if selected { "0.55" } else { "0" };
                let op_tick = if selected { "0.55" } else { "0" };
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
                    // N/S/E/W ticks
                    line {
                        x1: "0", y1: "{tick_in_neg}",
                        x2: "0", y2: "{tick_out_neg}",
                        stroke: "{SATURN_AMBER}", stroke_width: "1.2",
                        opacity: "{op_tick}", pointer_events: "none",
                    }
                    line {
                        x1: "0", y1: "{CROSSHAIR_TICK_INNER}",
                        x2: "0", y2: "{CROSSHAIR_TICK_OUTER}",
                        stroke: "{SATURN_AMBER}", stroke_width: "1.2",
                        opacity: "{op_tick}", pointer_events: "none",
                    }
                    line {
                        x1: "{CROSSHAIR_TICK_INNER}", y1: "0",
                        x2: "{CROSSHAIR_TICK_OUTER}", y2: "0",
                        stroke: "{SATURN_AMBER}", stroke_width: "1.2",
                        opacity: "{op_tick}", pointer_events: "none",
                    }
                    line {
                        x1: "{tick_in_neg}", y1: "0",
                        x2: "{tick_out_neg}", y2: "0",
                        stroke: "{SATURN_AMBER}", stroke_width: "1.2",
                        opacity: "{op_tick}", pointer_events: "none",
                    }
                }
            }

            // (2b) Box-select marker — crosshair inner ring without the ticks.
            circle {
                cx: "0", cy: "0",
                r: "{CROSSHAIR_INNER_R}",
                fill: "none",
                stroke: "{SATURN_AMBER}",
                stroke_width: "1.2",
                opacity: "{box_ring_opacity}",
                pointer_events: "none",
            }

            // (3) Remote-user focus ring, outside the crosshair so both coexist.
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
            // (3b) Saturn ring — thin rust halo on every node; low opacity so
            // it doesn't compete with status rings / pulse / crosshair.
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

            // (4) Visible node dot; pointer-events off so the hit target catches input.
            circle {
                cx: "0",
                cy: "0",
                r: "{radius}",
                fill: "{fill}",
                pointer_events: "none",
            }

            // (4b) Avatar over the dot, status color demoted to a rim ring.
            // Always-rendered + opacity-toggled like every other decoration.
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

            // (5) Invisible hit target: `fill: none` + `pointer_events: all` is
            // hit-testable without painting. All input handlers live here.
            circle {
                cx: "0",
                cy: "0",
                r: "{hit_radius}",
                fill: "none",
                pointer_events: "all",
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
                    // Suppressed canvas mousedown can't dismiss — do it here.
                    // A selected node becomes a group-drag handle instead.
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
                    let mut ui_w = ui.write();
                    ui_w.dragging_node = Some(node_id_down.clone());
                    ui_w.pinned_node = Some(node_id_down.clone());
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                    drop(ui_w);
                    // Canvas-frame coords: event target is the node, not the canvas.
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

            // (6) Label — selected: amber UPPERCASE; busy: cream; idle: muted.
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
                        // y="0" + translateY(): browsers don't reliably fire CSS
                        // transitions off SVG `y` attribute diffs; transforms do.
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

            // (7) Inbox badge — always-rendered + opacity-toggled (VDOM workaround).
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
