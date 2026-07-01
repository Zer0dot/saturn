use dioxus::prelude::*;

use crate::helpers::format::{connection_dot_color, connection_status_label, last_event_label};
use crate::models::{Action, ConnectionState, GraphState, Keymap, UiState};

// ============================================================================
// SSE connection status — diagnostic, not user-facing-critical, so it lives at
// the bottom of Settings rather than a persistent status bar. Presentation
// only; reads the shared ConnectionState signal written by the SSE handlers.
// The agents-panel toggle shares this section: a status/control row that both
// shows the live agent count and opens/closes the nodes panel (mirroring the
// N hotkey), keeping the top toolbar uncluttered.
// ============================================================================

#[component]
pub fn ConnectionSection() -> Element {
    let conn = use_context::<Signal<ConnectionState>>();
    let conn_read = conn.read();

    let connected = conn_read.sse_connected;
    let reconnecting = conn_read.reconnecting;
    let status_text = connection_status_label(connected, reconnecting);
    let dot_color = connection_dot_color(connected, reconnecting);
    let attempts = conn_read.reconnect_attempts;
    let show_attempts = !connected && reconnecting && attempts > 0;

    let last_event_text = last_event_label(conn_read.last_event_at);

    let graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let agent_count = graph.read().agent_count();
    let panel_open = ui.read().sidebar_open;

    let keymap = use_context::<Signal<Keymap>>();
    let nodes_hint = keymap.read().binding(Action::ToggleNodesSidebar).display();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Connection"
            }
            button {
                class: "flex items-center justify-between text-xs font-mono w-full hover:opacity-80 transition-opacity",
                title: "Toggle nodes panel ({nodes_hint})",
                onclick: move |_| {
                    let current = ui.read().sidebar_open;
                    ui.write().sidebar_open = !current;
                },
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-mute", "AGENTS" }
                    span { class: "text-cream", "{agent_count}" }
                }
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-mute opacity-60", if panel_open { "hide" } else { "show" } }
                    kbd {
                        class: "font-mono text-[10px] text-cream bg-gray-700/40 border border-gray-700 rounded px-1 py-0.5",
                        "{nodes_hint}"
                    }
                }
            }
            div {
                class: "flex items-center justify-between text-xs font-mono",
                div {
                    class: "flex items-center gap-2",
                    span {
                        class: "inline-block w-1.5 h-1.5 rounded-full",
                        style: "background-color: {dot_color}; box-shadow: 0 0 6px {dot_color};",
                    }
                    span { class: "text-cream", "{status_text}" }
                    if show_attempts {
                        span { class: "text-mute opacity-60", "· attempt {attempts}" }
                    }
                }
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-mute opacity-60", "last event" }
                    span { class: "text-cream", "{last_event_text}" }
                }
            }
        }
    }
}
