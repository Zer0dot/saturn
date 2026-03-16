use dioxus::prelude::*;

use crate::helpers::color::{node_fill, node_stroke, workstream_color};
use crate::models::{AgentStatus, GraphState, UiState};

pub const NODE_RADIUS: f64 = 20.0;

#[component]
pub fn NodeCircle(
    id: String,
    title: String,
    status: AgentStatus,
    workstream: Option<String>,
    x: f64,
    y: f64,
    inbox_count: u32,
    selected: bool,
    compacting: bool,
    interrupted: bool,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut graph = use_context::<Signal<GraphState>>();

    let fill = node_fill(&status);
    let stroke = if let Some(ref ws) = workstream {
        workstream_color(ws)
    } else {
        node_stroke(&status).to_string()
    };

    let stroke_width = if selected { "3" } else { "2" };
    let opacity = if matches!(status, AgentStatus::Terminated) { "0.4" } else { "1.0" };

    let is_user = id == "user";
    let display_title = if is_user { "User".to_string() } else { title.clone() };
    let is_executing = matches!(status, AgentStatus::Executing);

    let node_id_click = id.clone();
    let node_id_down = id.clone();

    // Tooltip text
    let tooltip = if is_user {
        "User (you)".to_string()
    } else {
        format!("{title} | {} | inbox: {inbox_count}", status.label())
    };

    // Glow ring circumference for executing animation
    let glow_circumference = 2.0 * std::f64::consts::PI * (NODE_RADIUS + 4.0);

    rsx! {
        g {
            opacity: "{opacity}",

            // Status ring — always rendered to avoid Dioxus VDOM diffing
            // issues with conditional SVG elements. Hidden via opacity when inactive.
            {
                let (ring_stroke, ring_opacity, ring_class) = if interrupted {
                    ("#ef4444", "0.8", "compaction-ring")
                } else if compacting {
                    ("#f59e0b", "0.7", "compaction-ring")
                } else if is_executing {
                    ("#3b82f6", "0.6", "glow-ring")
                } else {
                    ("none", "0", "")
                };
                rsx! {
                    circle {
                        cx: "{x}",
                        cy: "{y}",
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

            // Node circle
            circle {
                cx: "{x}",
                cy: "{y}",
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
                        if ui_w.pinned_cards.contains(&node_id_click) {
                            // Already pinned and visible — no-op
                        } else if ui_w.selected_node.as_deref() == Some(node_id_click.as_str()) {
                            ui_w.selected_node = None;
                        } else {
                            ui_w.selected_node = Some(node_id_click.clone());
                        }
                    }
                },
                onmousedown: move |evt| {
                    evt.stop_propagation();
                    // Unpin the previously pinned node
                    let prev_pinned = ui.read().pinned_node.clone();
                    if let Some(ref prev_id) = prev_pinned {
                        if prev_id != &node_id_down {
                            if let Some(prev_node) = graph.write().nodes.get_mut(prev_id) {
                                prev_node.pinned = false;
                            }
                        }
                    }
                    let coords = evt.page_coordinates();
                    let mut ui_w = ui.write();
                    ui_w.dragging_node = Some(node_id_down.clone());
                    ui_w.pinned_node = Some(node_id_down.clone());
                    ui_w.last_mouse_x = coords.x;
                    ui_w.last_mouse_y = coords.y;
                    ui_w.mouse_down_x = coords.x;
                    ui_w.mouse_down_y = coords.y;
                },
                // SVG title element for native tooltip
                title { "{tooltip}" }
            }

            // Title label below node
            text {
                x: "{x}",
                y: "{y + NODE_RADIUS + 14.0}",
                text_anchor: "middle",
                fill: "#94a3b8",
                font_size: "11",
                class: "node-label",
                "{display_title}"
            }

            // Inbox count badge
            if inbox_count > 0 {
                circle {
                    cx: "{x + NODE_RADIUS * 0.7}",
                    cy: "{y - NODE_RADIUS * 0.7}",
                    r: "8",
                    fill: "#ef4444",
                }
                text {
                    x: "{x + NODE_RADIUS * 0.7}",
                    y: "{y - NODE_RADIUS * 0.7 + 3.5}",
                    text_anchor: "middle",
                    fill: "white",
                    font_size: "9",
                    font_weight: "bold",
                    class: "node-label",
                    "{inbox_count}"
                }
            }
        }
    }
}
