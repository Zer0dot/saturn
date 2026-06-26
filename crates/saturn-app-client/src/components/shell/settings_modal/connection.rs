use dioxus::prelude::*;

use crate::helpers::format::{connection_dot_color, connection_status_label, last_event_label};
use crate::models::ConnectionState;

// ============================================================================
// SSE connection status — diagnostic, not user-facing-critical, so it lives at
// the bottom of Settings rather than a persistent status bar. Presentation
// only; reads the shared ConnectionState signal written by the SSE handlers.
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

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Connection"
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
