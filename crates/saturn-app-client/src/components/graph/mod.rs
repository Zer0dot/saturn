mod backdrop;
mod cursors;
mod edge_line;
mod node;
mod particle;
mod position_dom;
mod workstream_hull;

pub use backdrop::{BackdropDefs, ViewportBackdrop, ViewportRingBand, ViewportStarfield};
pub use edge_line::{AskedEdgeLine, EdgeLine};
pub use node::NodeCircle;
pub use particle::ParticleLayer;
pub use position_dom::sync_document_positions;
pub use workstream_hull::WorkstreamHulls;

use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;

use crate::helpers::color::user_color;
use crate::models::{
    AskUserState, AskedEdgesState, BoxSelectState, CameraState, CurrentUserState, GraphState,
    NodePositions, PointerState, PresenceState, SimState, UiState,
};
use node::NODE_RADIUS;

/// Renders all graph elements: hulls, edges, particles, then nodes.
#[component]
pub fn GraphLayer() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let positions = use_context::<Signal<NodePositions>>();
    let pointer = use_context::<Signal<PointerState>>();
    let ui = use_context::<Signal<UiState>>();
    let cam = use_context::<Signal<CameraState>>();
    let sim = use_context::<Signal<SimState>>();
    let ask_user = use_context::<Signal<AskUserState>>();
    let asked_edges = use_context::<Signal<AskedEdgesState>>();
    let presence = use_context::<Signal<PresenceState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let box_select = use_context::<Signal<BoxSelectState>>();

    use_effect(move || {
        let positions_read = positions.read();
        let graph_read = graph.read();
        let asked_read = asked_edges.read();
        if let Some(document) = web_sys::window().and_then(|window| window.document()) {
            position_dom::sync_document_positions(
                &document,
                &graph_read,
                &positions_read,
                &asked_read,
            );
        }
    });

    // Memoed so 60Hz position writes don't re-render GraphLayer, only the flip.
    let display_ready = use_memo(move || positions.read().display_ready);
    let edge_fade = use_memo(move || {
        let params = &sim.read().params;
        (params.edge_fade_duration_secs, params.edge_min_opacity)
    });

    // Gate render until display_ready (positions + auto-fit both settled) to
    // avoid a seeded-layout flash. Empty canvas never sets display_ready, so
    // placement still falls through — nothing to flash yet.
    if !display_ready() && ui.read().creating_node.is_none() && ui.read().restoring_agent.is_none()
    {
        return rsx! {};
    }

    let graph_read = graph.read();
    let positions_read = positions.peek();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    // creating_node or restoring_agent arms click-to-place → ghost shows for both.
    let placing = ui_read.creating_node.is_some() || ui_read.restoring_agent.is_some();
    let dragging_node = ui_read.dragging_node.clone();
    drop(ui_read);

    // Hoisted out of the loop so per-signal writes don't re-render every node.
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
    let box_selected: HashSet<String> = box_select.read().selected.clone();
    // Read `pointer` only while placing, else it re-renders on every mouse move.
    let (ghost_gx, ghost_gy) = if placing {
        let (lx, ly) = {
            let p = pointer.read();
            (p.last_mouse_x, p.last_mouse_y)
        };
        let (vw, vh) = viewport_size();
        let (ax, ay) = ghost_screen_anchor(lx, ly, vw, vh);
        cam.read().camera.screen_to_world(ax, ay)
    } else {
        (0.0, 0.0)
    };

    let (fade_duration, min_opacity) = edge_fade();
    let now = js_sys::Date::now() / 1000.0;

    rsx! {
        // userSpaceOnUse keeps ref_x in world units so the arrow tip clears the node.
        defs {
            marker {
                id: "arrowhead",
                marker_units: "userSpaceOnUse",
                marker_width: "10",
                marker_height: "7",
                ref_x: "18",
                ref_y: "3.5",
                orient: "auto",
                // Slightly higher opacity than the edge line so direction stays readable.
                fill: "rgba(212,168,87,0.65)",
                polygon {
                    points: "0 0, 10 3.5, 0 7",
                }
            }
        }

        WorkstreamHulls {}

        for edge in graph_read.edges.values().filter(|e| e.should_render()) {
            EdgeLine {
                key: "{edge.from}-{edge.to}",
                from_id: edge.from.clone(),
                to_id: edge.to.clone(),
                initial_position: edge_position(&positions_read, &edge.from, &edge.to),
                message_count: edge.message_count,
                pending_callback: edge.has_pending_callback(),
                edge_opacity: edge.opacity(now, fade_duration, min_opacity),
            }
        }

        // Asked edges: agent-asker -> target while a fork answers.
        for (cb_id, ask) in asked_edges.read().by_callback.iter() {
            AskedEdgeLine {
                key: "{cb_id}",
                callback_id: cb_id.clone(),
                initial_position: edge_position(&positions_read, &ask.asker_id, &ask.target_id),
            }
        }

        ParticleLayer {}

        for node in graph_read.nodes.values() {
            {
                let (x, y) = positions_read.xy(&node.id).unwrap_or((0.0, 0.0));
                let in_drag_group =
                    in_drag_group(dragging_node.as_deref(), &box_selected, &node.id);
                let transition = if dragging_node.as_deref() == Some(node.id.as_str())
                    || in_drag_group
                {
                    "transition: none;"
                } else {
                    "transition: transform 50ms linear;"
                };
                rsx! {
                    g {
                        key: "{node.id}",
                        id: "{position_dom::node_dom_id(&node.id)}",
                        style: "{transition}",
                        transform: "translate({x}, {y})",
                        NodeCircle {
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
                            box_selected: box_selected.contains(&node.id),
                            avatar: graph_read.avatar_for(&node.id),
                        }
                    }
                }
            }
        }

        // Cursors render above nodes, below DOM card overlays.
        cursors::RemoteCursors {}

        // Always rendered, hidden via opacity (Dioxus 0.7 VDOM workaround).
        {
            let ghost_opacity = if placing { "0.6" } else { "0" };
            let (gx, gy) = (ghost_gx, ghost_gy);
            // Ring sized bigger than NODE_RADIUS so it reads as an affordance.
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

fn edge_position(positions: &NodePositions, from: &str, to: &str) -> Option<(f64, f64, f64, f64)> {
    let (x1, y1) = positions.xy(from)?;
    let (x2, y2) = positions.xy(to)?;
    Some((x1, y1, x2, y2))
}

/// True when `node_id` rides the active group drag: the drag handle and the
/// node are both selection members. Passed to `NodeCircle` as a prop — a
/// `box_select` read there would subscribe every node to per-mousemove
/// `shift_menu` writes.
fn in_drag_group(dragging: Option<&str>, selected: &HashSet<String>, node_id: &str) -> bool {
    dragging.is_some_and(|handle| selected.contains(handle)) && selected.contains(node_id)
}

/// Placement ghost anchor: live pointer position, or viewport center if the
/// pointer has never moved (origin `(0, 0)`) — avoids pinning to the corner.
fn ghost_screen_anchor(last_x: f64, last_y: f64, viewport_w: f64, viewport_h: f64) -> (f64, f64) {
    if last_x == 0.0 && last_y == 0.0 {
        (viewport_w / 2.0, viewport_h / 2.0)
    } else {
        (last_x, last_y)
    }
}

/// Inner viewport size, used only as the never-moved fallback for the ghost.
fn viewport_size() -> (f64, f64) {
    web_sys::window()
        .map(|w| {
            let vw = w
                .inner_width()
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(1000.0);
            let vh = w
                .inner_height()
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(700.0);
            (vw, vh)
        })
        .unwrap_or((1000.0, 700.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Camera;

    fn selection(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn drag_group_covers_every_member_when_handle_is_selected() {
        let sel = selection(&["a", "b"]);
        assert!(in_drag_group(Some("a"), &sel, "a"));
        assert!(in_drag_group(Some("a"), &sel, "b"));
        assert!(!in_drag_group(Some("a"), &sel, "c"));
    }

    #[test]
    fn solo_drag_of_unselected_handle_is_not_a_group_drag() {
        let sel = selection(&["a", "b"]);
        assert!(!in_drag_group(Some("z"), &sel, "a"));
        assert!(!in_drag_group(Some("z"), &sel, "z"));
    }

    #[test]
    fn selection_at_rest_has_no_drag_group() {
        let sel = selection(&["a", "b"]);
        assert!(!in_drag_group(None, &sel, "a"));
    }

    #[test]
    fn empty_selection_never_forms_a_drag_group() {
        let sel = HashSet::new();
        assert!(!in_drag_group(Some("a"), &sel, "a"));
    }

    #[test]
    fn ghost_anchor_uses_live_pointer_position() {
        assert_eq!(
            ghost_screen_anchor(120.0, 80.0, 1000.0, 700.0),
            (120.0, 80.0)
        );
    }

    #[test]
    fn ghost_anchor_falls_back_to_viewport_center_before_first_move() {
        assert_eq!(ghost_screen_anchor(0.0, 0.0, 1000.0, 700.0), (500.0, 350.0));
    }

    #[test]
    fn ghost_world_position_derives_from_anchor_through_camera() {
        let camera = Camera {
            x: 100.0,
            y: 50.0,
            zoom: 2.0,
        };
        let (ax, ay) = ghost_screen_anchor(300.0, 250.0, 1000.0, 700.0);
        assert_eq!(camera.screen_to_world(ax, ay), (100.0, 100.0));
    }
}
