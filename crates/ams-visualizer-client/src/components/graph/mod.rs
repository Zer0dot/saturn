mod cursors;
mod edge_line;
mod node;
mod particle;
mod workstream_hull;

pub use edge_line::{AskedEdgeLine, EdgeLine};
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use workstream_hull::WorkstreamHulls;

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;

use crate::helpers::color::user_color;
use crate::models::{
    AskUserState, AskedEdgesState, CurrentUserState, GraphState, NodePositions, PointerState,
    PresenceState, SimState, UiState,
};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let pointer = use_context::<Signal<PointerState>>();
    let ui = use_context::<Signal<UiState>>();
    let sim = use_context::<Signal<SimState>>();
    let ask_user = use_context::<Signal<AskUserState>>();
    let asked_edges = use_context::<Signal<AskedEdgesState>>();
    let presence = use_context::<Signal<PresenceState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    let graph_read = graph.read();
    let _positions_read = positions.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let creating = ui_read.creating_node;
    let camera = ui_read.camera.clone();
    drop(ui_read);

    // Derived per-node state computed once at the parent so a single AskUser /
    // Presence / CurrentUser write doesn't re-render every node in the graph.
    let pending_questions: HashSet<String> = ask_user
        .read()
        .pending
        .iter()
        .map(|q| q.agent_id.clone())
        .collect();
    let remote_focus_by_agent: HashMap<String, String> = presence
        .read()
        .cursors
        .values()
        .filter_map(|c| {
            c.focused_agent
                .as_ref()
                .map(|a| (a.clone(), c.color.clone()))
        })
        .collect();
    let current_user_color: Option<String> = current_user
        .read()
        .user
        .as_ref()
        .map(|u| user_color(&u.id).to_string());
    let (ghost_screen_x, ghost_screen_y) = {
        let p = pointer.read();
        (p.last_mouse_x, p.last_mouse_y)
    };

    let (fade_duration, min_opacity) = {
        let p = &sim.read().params;
        (p.edge_fade_duration_secs, p.edge_min_opacity)
    };
    let now = js_sys::Date::now() / 1000.0;

    rsx! {
        // Arrowhead marker definition
        defs {
            marker {
                id: "arrowhead",
                marker_width: "10",
                marker_height: "7",
                ref_x: "28",
                ref_y: "3.5",
                orient: "auto",
                fill: "#475569",
                polygon {
                    points: "0 0, 10 3.5, 0 7",
                }
            }
        }

        // Workstream hulls (behind everything)
        WorkstreamHulls {}

        // Edges
        for edge in graph_read.edges.values().filter(|e| e.should_render()) {
            EdgeLine {
                key: "{edge.from}-{edge.to}",
                from_id: edge.from.clone(),
                to_id: edge.to.clone(),
                message_count: edge.message_count,
                pending_callback: edge.has_pending_callback(),
                edge_opacity: edge.opacity(now, fade_duration, min_opacity),
            }
        }

        // Asked edges (dotted blue) — agent-asker → target while a fork answers.
        for (cb_id, ask) in asked_edges.read().by_callback.iter() {
            AskedEdgeLine {
                key: "{cb_id}",
                asker_id: ask.asker_id.clone(),
                target_id: ask.target_id.clone(),
            }
        }

        // Particles (animated messages)
        ParticleLayer {}

        // Nodes
        for node in graph_read.nodes.values() {
            NodeCircle {
                key: "{node.id}",
                id: node.id.clone(),
                title: node.title.clone(),
                status: node.status.clone(),
                workstream: node.workstream.clone(),
                inbox_count: node.inbox_count,
                selected: selected.as_deref() == Some(node.id.as_str()),
                compacting: node.compacting,
                interrupted: node.interrupted,
                has_pending_question: pending_questions.contains(&node.id),
                remote_focus: remote_focus_by_agent.get(&node.id).cloned(),
                current_user_color: current_user_color.clone(),
                is_ephemeral: node.is_ephemeral(),
            }
        }

        // Remote user cursors (above nodes, below DOM card overlays)
        cursors::RemoteCursors {}

        // Ghost preview when dragging a new agent from the sidebar.
        // Always rendered, hidden via opacity — Dioxus 0.7 VDOM workaround.
        {
            let ghost_visible = creating.is_some();
            let ghost_opacity = if ghost_visible { "0.6" } else { "0" };
            let (gx, gy) = if ghost_visible {
                camera.screen_to_world(ghost_screen_x, ghost_screen_y)
            } else {
                (0.0, 0.0)
            };
            let label_y = gy + NODE_RADIUS + 14.0;
            rsx! {
                circle {
                    cx: "{gx}",
                    cy: "{gy}",
                    r: "{NODE_RADIUS}",
                    fill: "#1e293b",
                    stroke: "#3b82f6",
                    stroke_width: "2",
                    stroke_dasharray: "6,3",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                }
                text {
                    x: "{gx}",
                    y: "{label_y}",
                    text_anchor: "middle",
                    fill: "#94a3b8",
                    font_size: "11",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                    class: "node-label",
                    "Drop to place"
                }
            }
        }
    }
}
