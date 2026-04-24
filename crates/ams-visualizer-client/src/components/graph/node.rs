use dioxus::prelude::*;

use crate::helpers::color::{node_fill, node_stroke, user_color, workstream_color};
use crate::models::{
    AgentStatus, AskUserState, Connection, CurrentUserState, GraphState, NodeCategory,
    NodePositions, PointerState, PresenceState, UiState,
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
    let mut graph = use_context::<Signal<GraphState>>();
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

            // Port circles
            {
                let ports = NodeCategory::Agent.ports();
                    let connecting = ui.read().connecting_from.clone();
                    rsx! {
                        for port in ports.iter() {
                            {
                                let px = NODE_RADIUS * port.angle.cos();
                                let py = NODE_RADIUS * port.angle.sin();
                                let port_id = port.id;
                                let port_kind = port.kind;
                                let node_id_port_down = id.clone();
                                let node_id_port_up = id.clone();

                                // Determine port visual state
                                let (port_fill, port_r, port_stroke_w) = if let Some((ref from_node, from_port_id)) = connecting {
                                    // Connection drag is active
                                    if from_node == &id && from_port_id == port_id {
                                        // Source port — highlighted
                                        (port_kind.color(), 6.0, 2.0)
                                    } else {
                                        // Check if this is a valid target (either direction)
                                        let from_kind = crate::models::find_port_kind(from_port_id);
                                        let valid_target = from_node != &id
                                            && from_kind.is_some_and(|fk| fk.can_connect_either(port_kind));
                                        if valid_target {
                                            (port_kind.color(), 6.0, 2.0) // Valid target — highlighted
                                        } else {
                                            ("#1e293b", 4.0, 1.0) // Invalid — dimmed
                                        }
                                    }
                                } else {
                                    // No connection drag — normal appearance
                                    ("#1e293b", 4.0, 1.5)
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
                                                // Validate connection (either direction)
                                                let drag_kind = crate::models::find_port_kind(drag_port_id);
                                                let valid = drag_node != node_id_port_up
                                                    && drag_kind.is_some_and(|dk| dk.can_connect_either(port_kind));
                                                if valid {
                                                    // Normalize: ToolOut is always "from"
                                                    let (from_node, from_port, to_node, to_port) =
                                                        if drag_port_id == "tool-out" {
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
