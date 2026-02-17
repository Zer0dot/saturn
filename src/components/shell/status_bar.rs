use dioxus::prelude::*;

use crate::models::ConnectionState;

#[component]
pub fn StatusBar() -> Element {
    let conn = use_context::<Signal<ConnectionState>>();
    let conn_read = conn.read();

    let (status_text, dot_color) = if conn_read.sse_connected {
        ("connected", "#22c55e")
    } else {
        ("disconnected", "#ef4444")
    };

    let last_event_text = match conn_read.last_event_at {
        Some(ts) => crate::helpers::format::relative_time(ts),
        None => "never".to_string(),
    };

    rsx! {
        div {
            class: "flex items-center justify-between px-4 py-1.5 bg-gray-900 border-t border-gray-700 text-xs text-gray-400 select-none",
            div {
                class: "flex items-center gap-2",
                span { "SSE: {status_text}" }
                span {
                    class: "inline-block w-2 h-2 rounded-full",
                    style: "background-color: {dot_color}",
                }
            }
            span { "last event: {last_event_text}" }
        }
    }
}
