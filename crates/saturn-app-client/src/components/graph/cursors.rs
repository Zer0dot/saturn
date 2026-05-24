use dioxus::prelude::*;

use crate::models::{CurrentUserState, PresenceState};

/// Renders remote users' cursors as colored dots with name labels in the
/// SVG graph layer. Each cursor is positioned at world coordinates (the
/// parent `<g>` already applies the camera transform).
#[component]
pub fn RemoteCursors() -> Element {
    let presence = use_context::<Signal<PresenceState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let my_id = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.id.clone())
        .unwrap_or_default();

    let cursors: Vec<_> = presence
        .read()
        .cursors
        .values()
        .filter(|c| c.user_id != my_id)
        .cloned()
        .collect();

    rsx! {
        for cursor in cursors {
            g {
                key: "{cursor.user_id}",
                pointer_events: "none",
                // CSS transition smooths the 30Hz position updates
                style: "transition: transform 50ms linear;",
                transform: "translate({cursor.world_x}, {cursor.world_y})",
                // Arrow cursor shape — tip at origin, angled like a default pointer
                path {
                    d: "M 0 0 L 4 14 L 7 10 L 12 12 L 5.5 7.5 L 10 5.5 Z",
                    fill: "{cursor.color}",
                    stroke: "#111827",
                    stroke_width: "1",
                    opacity: "0.9",
                }
                // Name label
                text {
                    x: "14",
                    y: "16",
                    fill: "{cursor.color}",
                    font_size: "10",
                    class: "node-label",
                    "{cursor.display_name}"
                }
            }
        }
    }
}
