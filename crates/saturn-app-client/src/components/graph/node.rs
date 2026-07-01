use dioxus::prelude::*;

use crate::helpers::color::node_fill;
use crate::models::{AgentStatus, NodePositions, PointerState, UiState};

/// Visible radius of a node. The Saturn brief specifies r=3.5; this is
/// scaled ~3× because at literal 3.5 the dots were unreadable + unclickable
/// without Phase 5's nodes-list overlay carrying selection load. All Saturn
/// crosshair / pulse / focus geometry below scales together to preserve
/// proportions.
pub const NODE_RADIUS: f64 = 10.5;
/// Invisible click/drag hit target. Wider than the visible dot for forgiving
/// mouse precision.
pub const HIT_RADIUS: f64 = 27.0;

// Selection crosshair geometry — fixed values, all nodes are the same size
// so the crosshair is too. Scaled in lockstep with NODE_RADIUS above.
const CROSSHAIR_INNER_R: f64 = 24.0;
const CROSSHAIR_OUTER_R: f64 = 42.0;
const CROSSHAIR_TICK_INNER: f64 = 33.0;
const CROSSHAIR_TICK_OUTER: f64 = 48.0;
const SATURN_AMBER: &str = "#e89a3c";

// Remote focus ring sits outside the crosshair so both can coexist.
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
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();

    // Read this node's current position. Position lives in its own signal so
    // that AgentPanel/HistoryView (which subscribe to `graph` only) aren't
    // re-rendered when positions change at 60Hz during drag or sim tick.
    let (x, y) = positions.read().xy(&id).unwrap_or((0.0, 0.0));

    let fill = node_fill(&status);
    // workstream identity now reads from the background hulls, not per-node
    // stroke; current_user_color used to drive a local-selection ring that's
    // replaced by the amber crosshair below.
    let _ = (workstream, &current_user_color);

    // Ephemeral forks render at half radius + reduced opacity so the eye
    // reads them as transient probes. They orbit their parent (positioned by
    // `sim::update_orbits`) and skip drag/right-click handlers.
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

    // Status ring: priority interrupted > compacting > pending_question >
    // executing. Each maps to a Saturn-palette color. Executing uses the
    // expanding `saturn-pulse` animation; the others keep their pre-existing
    // animation classes (compaction-ring opacity pulse / glow-ring transform
    // rotate) so they remain visually distinct from busy.
    let (status_stroke, status_class, status_r) = if interrupted {
        (Some("#ff9a3c"), "compaction-ring", 21.0_f64)
    } else if compacting {
        (Some("#b8772a"), "compaction-ring", 21.0_f64)
    } else if has_pending_question {
        (Some("#d4a857"), "glow-ring", 21.0_f64)
    } else if is_executing {
        (Some(SATURN_AMBER), "saturn-pulse", 13.0_f64) // r overridden by keyframe
    } else {
        (None, "", 0.0_f64)
    };

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    let tooltip = format!("{title} | {} | inbox: {}", status.label(), inbox_count);

    // Disable CSS transition while this node is being dragged locally —
    // otherwise the 100ms transition makes the node lag behind the cursor.
    let is_dragging = ui.read().dragging_node.as_deref() == Some(id.as_str());
    let transition = if is_dragging {
        "transition: none;"
    } else {
        "transition: transform 50ms linear;"
    };

    // Fixed-size inbox badge — sized in absolute pixels rather than relative
    // to node radius, since r=3.5 would otherwise produce an illegible 1.4px
    // badge. Positioned NE of the node, just outside the visible dot.
    const BADGE_R: f64 = 7.0;
    const BADGE_X: f64 = 11.0;
    const BADGE_Y: f64 = -11.0;
    const BADGE_FONT_SIZE: f64 = 9.0;
    let badge_text_y = BADGE_Y + BADGE_FONT_SIZE * 0.39;

    // Label position is conditional: when unselected, sit close above the
    // node (12px above its edge); when selected, jump above the entire
    // crosshair (6px above the outer tick) so the label doesn't clash with
    // the N tick and inner rings. Smoothed by a CSS transition on `y`
    // (SVG2 geometry properties are CSS-animatable in modern browsers).
    let label_y = if selected {
        -(CROSSHAIR_TICK_OUTER + 6.0)
    } else {
        -(radius + 12.0)
    };

    // Crosshair tick endpoints precomputed — Dioxus rsx attribute values
    // don't accept a `-{expr}` prefix in format strings; bind the negated
    // values as plain locals and interpolate normally.
    let tick_in_neg = -CROSSHAIR_TICK_INNER;
    let tick_out_neg = -CROSSHAIR_TICK_OUTER;

    rsx! {
        g {
            style: "{transition}",
            transform: "translate({x}, {y})",
            opacity: "{opacity}",

            // (1) Busy pulse / status ring — rendered at world origin around
            // the node. `saturn-pulse` animates `r` via CSS keyframes; the
            // base r attr is its 0% value. Other status classes animate
            // opacity / dashoffset and respect the static r attr.
            //
            // Always-rendered + opacity-toggled per Dioxus 0.7 VDOM workaround
            // (conditional inserts crash diffing on rapid re-renders).
            {
                let visible = status_stroke.is_some();
                let stroke = status_stroke.unwrap_or("none");
                let op = if visible { "1" } else { "0" };
                // Dasharray in **absolute** path-length units (no pathLength
                // normalisation) so the saturn-pulse `r` animation creates a
                // multi-arc burst: as r grows 13 → 39 the same fixed-length
                // dash pattern wraps more times around the larger circle,
                // breaking the expanding ring into several arcs of varying
                // visible lengths.
                //
                // For glow-ring, the dashoffset wraparound has to land at
                // exactly -circumference for a seamless loop. We pass that
                // value to the keyframe via the `--glow-cycle` CSS custom
                // property (computed in Rust at the status_r used for
                // glow-ring), so the offset is precise.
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

            // (2) Selection crosshair — Saturn brief, amber, only on the
            // selected node. Inner solid ring + outer dashed ring + four
            // ticks at N/S/E/W. Always-rendered + opacity-toggled.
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

            // (3) Remote-user focus ring — sits outside the crosshair so it
            // can coexist with local selection. Uses the remote user's color.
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
            // (3b) Saturn ring — thin rust halo around every node, gives
            // each agent a planet-ring silhouette. Color from the brief's
            // "ring base" token (--rust #b8772a). Opacity tuned low so the
            // ring reads as identity vocabulary, not visual noise, and
            // doesn't compete with status rings / pulse / crosshair.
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

            // (4) Visible node circle — Saturn dot, no stroke, fill only.
            // Pointer-events off so the wider hit target below catches input.
            circle {
                cx: "0",
                cy: "0",
                r: "{radius}",
                fill: "{fill}",
                pointer_events: "none",
            }

            // (5) Invisible hit-target circle — `fill: none` with
            // `pointer_events: all` is hit-testable without painting. All
            // click / drag / context handlers live here so the user only
            // needs to land within HIT_RADIUS of the visible dot.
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
                    // Seed the ghost pointer in canvas-element frame (the event
                    // target here is the node, not the canvas, so derive it from
                    // the client point) — keeps it consistent with the canvas
                    // drag handler so a placement armed right after a drag paints
                    // at the cursor.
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

            // (6) Label — Saturn brief: selected = amber 11px mono UPPERCASE,
            // busy = cream 9px mono, idle = none (hover-only, TBD). For now,
            // show all labels (idle in mute) so users keep their bearings
            // pre-nodes-list. Hover-only idle labels land in Phase 5.
            {
                let label_opacity = if is_ephemeral { "0" } else { "1" };
                let (label_color, label_size, label_weight) = if selected {
                    (SATURN_AMBER, "11", "600")
                } else if is_executing {
                    ("#ede4c8", "9", "500")
                } else {
                    ("#7c8699", "9", "400")
                };
                let label_text = if selected { title.to_uppercase() } else { title.clone() };
                rsx! {
                    text {
                        x: "0",
                        // y="0" + transform: translateY() so the CSS transition
                        // actually fires. SVG2 makes `y` a CSS property in
                        // theory, but Dioxus diffs the attribute and the
                        // browser doesn't reliably trigger a transition off an
                        // attribute change — transforms are bulletproof.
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

            // (7) Inbox count badge — fixed-size, positioned NE of node.
            // Always-rendered + opacity-toggled per Dioxus 0.7 VDOM workaround.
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
