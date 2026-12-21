use dioxus::prelude::*;

use super::SettingsSection;

use crate::helpers::format::{connection_dot_color, connection_status_label, last_event_label};
use crate::models::{Action, ConnectionState, GraphState, Keymap, UiState};

/// Connection status plus the agents-panel toggle (mirrors the N hotkey).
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
    let agent_count = use_memo(move || graph.read().agent_count())();

    let keymap = use_context::<Signal<Keymap>>();
    let nodes_hint = keymap.read().binding(Action::ToggleNodesSidebar).display();

    rsx! {
        SettingsSection {
            title: "Connection",
            if crate::render_health::desktop::active() {
                button { id: "saturn-copy-live", class: "text-gold cursor-pointer", r#type: "button", "Copy diagnostics" }
            }
            button {
                class: "flex items-center justify-between text-xs font-mono w-full hover:opacity-80 transition-opacity",
                title: "Toggle nodes panel ({nodes_hint})",
                onclick: move |_| {
                    let mut ui = ui.write();
                    ui.sidebar_open = !ui.sidebar_open;
                },
                div {
                    class: "flex items-center gap-2",
                    span { class: "text-mute", "AGENTS" }
                    span { class: "text-cream", "{agent_count}" }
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
