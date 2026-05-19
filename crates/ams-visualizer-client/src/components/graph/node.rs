use dioxus::prelude::*;

use crate::helpers::color::{node_fill, node_stroke, workstream_color};
use crate::models::{AgentStatus, NodePositions, PointerState, UiState};

pub const NODE_RADIUS: f64 = 20.0;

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

    let local_selection_color = if selected { current_user_color } else { None };

    let fill = node_fill(&status);
    let stroke = if let Some(ref ws) = workstream {
        workstream_color(ws)
    } else {
        node_stroke(&status).to_string()
    };

    let stroke_width = if selected { "3" } else { "2" };
    // Ephemeral forks render smaller + translucent so the eye reads them as a
    // transient probe of the parent rather than a citizen of the canvas. They
    // orbit their parent (positioned by `sim::update_orbits`) and skip drag.
    let radius = if is_ephemeral { NODE_RADIUS * 0.5 } else { NODE_RADIUS };
    let opacity = if matches!(status, AgentStatus::Terminated) {
        "0.4"
    } else if is_ephemeral {
        "0.6"
    } else {
        "1.0"
    };

    let display_title = title.clone();
    let is_executing = matches!(status, AgentStatus::Executing);

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    // Tooltip text
    let tooltip = format!("{title} | {} | inbox: {inbox_count}", status.label());

    // Ring + badge geometry derived from the rendered `radius` (not the
    // constant NODE_RADIUS) so ephemeral half-radius forks render with
    // proportionally-sized status/selection/focus rings + inbox badge.
    // Otherwise an executing fork would have a full-size glow ring floating
    // 10px outside a 10px circle.
    let status_ring_r = radius + 4.0;
    let select_ring_r = radius + 7.0;
    let focus_ring_r = radius + 10.0;
    let glow_circumference = 2.0 * std::f64::consts::PI * status_ring_r;
    let badge_x = radius * 0.7;
    let badge_y = -(radius * 0.7);
    let badge_r = radius * 0.4;
    let badge_font_size = (radius * 0.45).max(6.0);

    // Disable CSS transition while this node is being dragged locally —
    // otherwise the 100ms transition makes the node lag behind the cursor.
    let is_dragging = ui.read().dragging_node.as_deref() == Some(id.as_str());
    let transition = if is_dragging { "transition: none;" } else { "transition: transform 50ms linear;" };

    rsx! {
        g {
            style: "{transition}",
            transform: "translate({x}, {y})",
            opacity: "{opacity}",

            // Status ring — always rendered, hidden via opacity when inactive.
            // Dioxus 0.7 VDOM workaround: conditional SVG elements crash the
            // diffing engine during rapid re-renders. Remove on 0.8+.
            // Priority: interrupted > compacting > pending_question > executing
            {
                let (ring_stroke, ring_opacity, ring_class) = if interrupted {
                    ("#ef4444", "0.8", "compaction-ring")
                } else if compacting {
                    ("#f59e0b", "0.7", "compaction-ring")
                } else if has_pending_question {
                    ("#a855f7", "0.8", "glow-ring")
                } else if is_executing {
                    ("#3b82f6", "0.6", "glow-ring")
                } else {
                    ("none", "0", "")
                };
                rsx! {
                    circle {
                        cx: "0",
                        cy: "0",
                        r: "{status_ring_r}",
                        fill: "none",
                        stroke: "{ring_stroke}",
                        stroke_width: "2",
                        stroke_dasharray: "{glow_circumference * 0.25},{glow_circumference * 0.75}",
                        class: "{ring_class}",
                        opacity: "{ring_opacity}",
                    }
                }
            }

            // Local selection ring — shows in current user's color when they
            // have this agent selected. Higher opacity than remote focus so
            // the user's own selection feels prominent.
            {
                let (sel_stroke, sel_opacity) = match &local_selection_color {
                    Some(color) => (color.as_str(), "0.9"),
                    None => ("none", "0"),
                };
                rsx! {
                    circle {
                        cx: "0",
                        cy: "0",
                        r: "{select_ring_r}",
                        fill: "none",
                        stroke: "{sel_stroke}",
                        stroke_width: "2.5",
                        opacity: "{sel_opacity}",
                    }
                }
            }

            // Remote user focus ring — shows when another user has this agent selected.
            // Slightly larger than the local selection ring so both can coexist.
            {
                let (focus_stroke, focus_opacity) = match &remote_focus {
                    Some(color) => (color.as_str(), "0.4"),
                    None => ("none", "0"),
                };
                rsx! {
                    circle {
                        cx: "0",
                        cy: "0",
                        r: "{focus_ring_r}",
                        fill: "none",
                        stroke: "{focus_stroke}",
                        stroke_width: "2",
                        opacity: "{focus_opacity}",
                    }
                }
            }

            // Node circle. Forks are non-draggable — orbit overrides any drag
            // every frame, so allowing drag would just feel broken.
            circle {
                cx: "0",
                cy: "0",
                r: "{radius}",
                fill: "{fill}",
                stroke: "{stroke}",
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
                        ui_w.selected_node = Some(node_id_click.clone());
                        ui_w.agent_panel_open = true;
                    }
                },
                oncontextmenu: {
                    let node_id_ctx = id.clone();
                    let is_terminated = matches!(status, AgentStatus::Terminated);
                    move |evt| {
                        // Right-click → open the user-as-asker composer for
                        // this agent. Forks are answer-only (`/ask` rejects
                        // them server-side); skip the affordance to avoid
                        // surfacing a guaranteed 400.
                        evt.prevent_default();
                        evt.stop_propagation();
                        if is_ephemeral || is_terminated {
                            return;
                        }
                        ui.write().ask_composer_target = Some(node_id_ctx.clone());
                    }
                },
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    if is_ephemeral {
                        return;
                    }
                    // Unpin the previously pinned node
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
                    let mut p = pointer.write();
                    p.last_mouse_x = coords.x;
                    p.last_mouse_y = coords.y;
                },
                // SVG title element for native tooltip
                title { "{tooltip}" }
            }

            // Title label below node. Skipped for ephemerals — they live ~1s,
            // and the label clutter would dominate at any concurrency.
            {
                let label_opacity = if is_ephemeral { "0" } else { "1" };
                rsx! {
                    text {
                        x: "0",
                        y: "{radius + 14.0}",
                        text_anchor: "middle",
                        fill: "#94a3b8",
                        font_size: "11",
                        class: "node-label",
                        opacity: "{label_opacity}",
                        "{display_title}"
                    }
                }
            }

            // Inbox count badge — always rendered, hidden via opacity.
            // Same Dioxus 0.7 VDOM workaround as status ring above.
            {
                let badge_opacity = if inbox_count > 0 { "1" } else { "0" };
                // Vertical baseline offset scales with font so the digit stays
                // centered. ~0.39 of font size approximates the cap-height/2
                // for default SVG font metrics.
                let badge_text_y = badge_y + badge_font_size * 0.39;
                rsx! {
                    circle {
                        cx: "{badge_x}",
                        cy: "{badge_y}",
                        r: "{badge_r}",
                        fill: "#ef4444",
                        opacity: "{badge_opacity}",
                    }
                    text {
                        x: "{badge_x}",
                        y: "{badge_text_y}",
                        text_anchor: "middle",
                        fill: "white",
                        font_size: "{badge_font_size}",
                        font_weight: "bold",
                        class: "node-label",
                        opacity: "{badge_opacity}",
                        "{inbox_count}"
                    }
                }
            }
        }
    }
}
