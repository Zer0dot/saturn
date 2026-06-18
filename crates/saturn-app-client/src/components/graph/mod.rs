mod backdrop;
mod cursors;
mod edge_line;
mod node;
mod particle;
mod workstream_hull;

pub use backdrop::{BackdropDefs, ViewportBackdrop, ViewportRingBand, ViewportStarfield};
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

    // Don't render any nodes/edges/hulls until positions AND the initial
    // camera fit are both settled. `display_ready` flips in the same write
    // as the auto-fit's camera update, so the first paint with nodes shows
    // them at their final position with the final camera — no seeded-layout
    // flash, no nodes-then-jump. The chart backdrop sits above this in
    // canvas.rs and keeps rendering throughout.
    //
    // Exception: while placing a node, fall through and render — on an empty
    // canvas `display_ready` is never true (no nodes → no fit), so this guard
    // would otherwise suppress the placement ghost for the very first agent.
    // With no nodes there's nothing to flash, so the carve-out is safe.
    if !positions.read().display_ready
        && ui.read().creating_node.is_none()
        && ui.read().restoring_agent.is_none()
    {
        return rsx! {};
    }

    let graph_read = graph.read();
    let _positions_read = positions.read();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    // Placement ghost shows for both a fresh-agent placement (`creating_node`)
    // and a terminated-agent restore (`restoring_agent`) — both arm the canvas's
    // next click to drop a node at the cursor.
    let placing = ui_read.creating_node.is_some() || ui_read.restoring_agent.is_some();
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
        // Arrowhead marker. With Saturn nodes at r=3.5, the default
        // marker_units (strokeWidth) leaves the arrow tip floating well
        // away from the node; switch to userSpaceOnUse so ref_x is in
        // world units and the tip lands just outside the visible node.
        // Phase 3 will repaint the arrow to gold edge color.
        defs {
            marker {
                id: "arrowhead",
                marker_units: "userSpaceOnUse",
                marker_width: "10",
                marker_height: "7",
                ref_x: "18",
                ref_y: "3.5",
                orient: "auto",
                // Match edge whisper tone — arrowheads sit at slightly higher
                // opacity than the line so direction stays readable.
                fill: "rgba(212,168,87,0.65)",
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
            let ghost_visible = placing;
            let ghost_opacity = if ghost_visible { "0.6" } else { "0" };
            let (gx, gy) = if ghost_visible {
                camera.screen_to_world(ghost_screen_x, ghost_screen_y)
            } else {
                (0.0, 0.0)
            };
            // Ghost: a slightly larger amber dashed ring telegraphs placement
            // before commit. Sized bigger than NODE_RADIUS so it reads as an
            // affordance, not a real node about to render in place.
            let label_y = gy + 18.0;
            rsx! {
                circle {
                    cx: "{gx}",
                    cy: "{gy}",
                    r: "10",
                    fill: "none",
                    stroke: "#e89a3c",
                    stroke_width: "1.2",
                    stroke_dasharray: "3 3",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                }
                circle {
                    cx: "{gx}",
                    cy: "{gy}",
                    r: "{NODE_RADIUS}",
                    fill: "#e89a3c",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                }
                text {
                    x: "{gx}",
                    y: "{label_y}",
                    text_anchor: "middle",
                    fill: "#e89a3c",
                    font_size: "9",
                    font_family: "'JetBrains Mono', ui-monospace, monospace",
                    letter_spacing: "0.12em",
                    opacity: "{ghost_opacity}",
                    pointer_events: "none",
                    class: "node-label",
                    "DROP TO PLACE"
                }
            }
        }
    }
}
