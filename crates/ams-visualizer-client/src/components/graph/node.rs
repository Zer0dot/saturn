use dioxus::prelude::*;

use crate::helpers::color::{node_fill, node_stroke, user_color, workstream_color};
use crate::models::{
    AgentStatus, AskUserState, CurrentUserState, NodePositions, PointerState, PresenceState,
    UiState,
};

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
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut positions = use_context::<Signal<NodePositions>>();
    let mut pointer = use_context::<Signal<PointerState>>();
    let ask_user = use_context::<Signal<AskUserState>>();
    let presence = use_context::<Signal<PresenceState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let has_pending_question = ask_user.read().pending.iter().any(|q| q.agent_id == id);

    // Read this node's current position. Position lives in its own signal so
    // that AgentPanel/HistoryView (which subscribe to `graph` only) aren't
    // re-rendered when positions change at 60Hz during drag or sim tick.
    let (x, y) = positions.read().xy(&id).unwrap_or((0.0, 0.0));

    // Check if any remote user has this agent focused
    let remote_focus = presence
        .read()
        .cursors
        .values()
        .find(|c| c.focused_agent.as_deref() == Some(id.as_str()))
        .map(|c| c.color.clone());

    // Local selection ring — current user's own selection, in their color
    let local_selection_color = if selected {
        current_user
            .read()
            .user
            .as_ref()
            .map(|u| user_color(&u.id).to_string())
    } else {
        None
    };

    let fill = node_fill(&status);
    let stroke = if let Some(ref ws) = workstream {
        workstream_color(ws)
    } else {
        node_stroke(&status).to_string()
    };

    let stroke_width = if selected { "3" } else { "2" };
    let opacity = if matches!(status, AgentStatus::Terminated) { "0.4" } else { "1.0" };

    let display_title = title.clone();
    let is_executing = matches!(status, AgentStatus::Executing);

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    // Tooltip text
    let tooltip = format!("{title} | {} | inbox: {inbox_count}", status.label());

    // Glow ring circumference for executing animation
    let glow_circumference = 2.0 * std::f64::consts::PI * (NODE_RADIUS + 4.0);

    // Badge offset values (precomputed for readability)
    let badge_x = NODE_RADIUS * 0.7;
    let badge_y = -(NODE_RADIUS * 0.7);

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
                        r: "{NODE_RADIUS + 4.0}",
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
                        r: "{NODE_RADIUS + 7.0}",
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
                        r: "{NODE_RADIUS + 10.0}",
                        fill: "none",
                        stroke: "{focus_stroke}",
                        stroke_width: "2",
                        opacity: "{focus_opacity}",
                    }
                }
            }

            // Node circle
            circle {
                cx: "0",
                cy: "0",
                r: "{NODE_RADIUS}",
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
                onmousedown: move |evt| {
                    evt.stop_propagation();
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

            // Title label below node
            text {
                x: "0",
                y: "{NODE_RADIUS + 14.0}",
                text_anchor: "middle",
                fill: "#94a3b8",
                font_size: "11",
                class: "node-label",
                "{display_title}"
            }

            // Inbox count badge — always rendered, hidden via opacity.
            // Same Dioxus 0.7 VDOM workaround as status ring above.
            {
                let badge_opacity = if inbox_count > 0 { "1" } else { "0" };
                rsx! {
                    circle {
                        cx: "{badge_x}",
                        cy: "{badge_y}",
                        r: "8",
                        fill: "#ef4444",
                        opacity: "{badge_opacity}",
                    }
                    text {
                        x: "{badge_x}",
                        y: "{badge_y + 3.5}",
                        text_anchor: "middle",
                        fill: "white",
                        font_size: "9",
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
