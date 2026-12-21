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

use crate::components::agent_panel::{viewport_height, viewport_width};
use crate::models::{
    AskUserState, AskedEdgesState, BoxSelectState, CameraState, GraphState, NodePositions,
    PointerState, PresenceState, SimState, UiState,
};
use node::NODE_RADIUS;
use position_dom::edge_position;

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

    // Memos keep 60Hz position, 30Hz cursor and marquee writes from
    // re-rendering every node; only a changed projection does.
    let display_ready = use_memo(move || positions.read().display_ready);
    let edge_fade = use_memo(move || {
        let params = &sim.read().params;
        (params.edge_fade_duration_secs, params.edge_min_opacity)
    });
    let pending_questions = use_memo(move || pending_agents(&ask_user.read()));
    let remote_focus_by_agent = use_memo(move || remote_focus_map(&presence.read()));
    let box_selected = use_memo(move || box_select.read().selected.clone());

    // Wait for positions + auto-fit to avoid a seeded-layout flash; an empty
    // canvas never gets there, so placement mode bypasses the gate.
    if !display_ready() && ui.read().creating_node.is_none() && ui.read().restoring_agent.is_none()
    {
        return rsx! {};
    }

    let graph_read = graph.read();
    let positions_read = positions.peek();
    let ui_read = ui.read();
    let selected = ui_read.selected_node.clone();
    let placing = ui_read.creating_node.is_some() || ui_read.restoring_agent.is_some();
    let dragging_node = ui_read.dragging_node.clone();
    drop(ui_read);

    let pending_questions = pending_questions.read();
    let remote_focus_by_agent = remote_focus_by_agent.read();
    let box_selected = box_selected.read();
    // Read `pointer` only while placing, else it re-renders on every mouse move.
    let (ghost_gx, ghost_gy) = if placing {
        let (lx, ly) = {
            let p = pointer.read();
            (p.last_mouse_x, p.last_mouse_y)
        };
        let (ax, ay) = ghost_screen_anchor(lx, ly, viewport_width(), viewport_height());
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
                            inbox_count: node.inbox_count,
                            selected: selected.as_deref() == Some(node.id.as_str()),
                            compacting: node.compacting,
                            interrupted: node.interrupted,
                            has_pending_question: pending_questions.contains(&node.id),
                            remote_focus: remote_focus_by_agent.get(&node.id).cloned(),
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

fn pending_agents(ask_user: &AskUserState) -> HashSet<String> {
    ask_user
        .pending
        .iter()
        .map(|q| q.agent_id.clone())
        .collect()
}

/// Focused agent id to the focusing remote user's cursor color.
fn remote_focus_map(presence: &PresenceState) -> HashMap<String, String> {
    presence
        .cursors
        .values()
        .filter_map(|c| Some((c.focused_agent.clone()?, c.color.clone())))
        .collect()
}

/// Handle and node both selected. Computed here, not in `NodeCircle`, so nodes
/// never subscribe to per-mousemove `box_select` writes.
fn in_drag_group(dragging: Option<&str>, selected: &HashSet<String>, node_id: &str) -> bool {
    dragging.is_some_and(|handle| selected.contains(handle)) && selected.contains(node_id)
}

/// Live pointer, or the viewport center while the pointer is still at origin.
fn ghost_screen_anchor(last_x: f64, last_y: f64, viewport_w: f64, viewport_h: f64) -> (f64, f64) {
    if last_x == 0.0 && last_y == 0.0 {
        (viewport_w / 2.0, viewport_h / 2.0)
    } else {
        (last_x, last_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Camera, RemoteCursor};

    #[test]
    fn remote_focus_keys_by_focused_agent_with_the_cursor_color() {
        let cursor = |user: &str, color: &str, focus: Option<&str>| RemoteCursor {
            user_id: user.into(),
            display_name: user.into(),
            color: color.into(),
            world_x: 0.0,
            world_y: 0.0,
            focused_agent: focus.map(String::from),
            last_update: 0.0,
        };
        let mut presence = PresenceState::default();
        for c in [cursor("u1", "#f00", Some("a1")), cursor("u2", "#0f0", None)] {
            presence.cursors.insert(c.user_id.clone(), c);
        }
        let expected = HashMap::from([("a1".to_string(), "#f00".to_string())]);
        assert_eq!(remote_focus_map(&presence), expected);
    }

    #[test]
    fn drag_group_needs_a_selected_handle_and_a_selected_node() {
        let sel: HashSet<String> = ["a", "b"].into_iter().map(String::from).collect();
        let empty = HashSet::new();
        for (handle, selected, node, expected) in [
            (Some("a"), &sel, "a", true),
            (Some("a"), &sel, "b", true),
            (Some("a"), &sel, "c", false),
            (Some("z"), &sel, "a", false),
            (Some("z"), &sel, "z", false),
            (None, &sel, "a", false),
            (Some("a"), &empty, "a", false),
        ] {
            assert_eq!(
                in_drag_group(handle, selected, node),
                expected,
                "{handle:?} {node}"
            );
        }
    }

    #[test]
    fn ghost_anchor_tracks_the_pointer_or_centers_before_first_move() {
        assert_eq!(
            ghost_screen_anchor(120.0, 80.0, 1000.0, 700.0),
            (120.0, 80.0)
        );
        assert_eq!(ghost_screen_anchor(0.0, 0.0, 1000.0, 700.0), (500.0, 350.0));
        let camera = Camera {
            x: 100.0,
            y: 50.0,
            zoom: 2.0,
        };
        let (ax, ay) = ghost_screen_anchor(300.0, 250.0, 1000.0, 700.0);
        assert_eq!(camera.screen_to_world(ax, ay), (100.0, 100.0));
    }
}
