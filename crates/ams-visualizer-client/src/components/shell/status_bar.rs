use dioxus::prelude::*;

use crate::models::ConnectionState;

#[component]
pub fn StatusBar() -> Element {
    let conn = use_context::<Signal<ConnectionState>>();
    let conn_read = conn.read();

    // Saturn semantic dot colors: --good (connected), --amber (reconnecting), --hot (disconnected).
    let (status_text, dot_color) = if conn_read.sse_connected {
        ("SSE OK", "#5ec27a")
    } else if conn_read.reconnecting {
        ("RECONNECTING", "#e89a3c")
    } else {
        ("DISCONNECTED", "#ff9a3c")
    };
    let attempts = conn_read.reconnect_attempts;

    let last_event_text = match conn_read.last_event_at {
        Some(ts) => crate::helpers::format::relative_time(ts).to_uppercase(),
        None => "NEVER".to_string(),
    };

    rsx! {
        div {
            // 22px statusbar per Saturn brief, JetBrains Mono, mute on dark.
            // `relative` so the corner brackets anchor here.
            class: "relative flex items-center justify-between px-3.5 bg-gray-800/85 backdrop-blur border-t border-gray-700 text-[10px] text-mute select-none z-[9999] font-mono",
            style: "height: 22px; letter-spacing: 0.12em;",

            div {
                class: "flex items-center gap-2",
                span {
                    class: "inline-block w-1.5 h-1.5 rounded-full",
                    style: "background-color: {dot_color}; box-shadow: 0 0 6px {dot_color};",
                }
                span { "{status_text}" }
                if !conn_read.sse_connected && conn_read.reconnecting && attempts > 0 {
                    span { class: "text-mute opacity-60", "· ATTEMPT {attempts}" }
                }
            }
            div {
                class: "flex items-center gap-2",
                span { class: "text-mute opacity-60", "LAST EVENT" }
                span { class: "text-cream", "{last_event_text}" }
            }
        }
    }
}
