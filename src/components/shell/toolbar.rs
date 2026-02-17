use dioxus::prelude::*;

use crate::models::{GraphState, WorkstreamState};

#[component]
pub fn Toolbar() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let workstreams = use_context::<Signal<WorkstreamState>>();

    let agent_count = graph.read().agent_count();
    let message_count = graph.read().message_count();
    let ws_count = workstreams.read().count();

    rsx! {
        div {
            class: "flex items-center justify-between px-4 py-2 bg-gray-900 border-b border-gray-700 text-sm text-gray-300 select-none",
            div {
                class: "flex items-center gap-6",
                span {
                    class: "text-white font-bold text-base tracking-wide",
                    "AMS"
                }
                span { "agents: {agent_count}" }
                span { "messages: {message_count}" }
                span { "workstreams: {ws_count}" }
            }
            div {
                class: "flex items-center gap-4 text-xs text-gray-500",
                span { "D: dev panel" }
                span { "F: fit view" }
                span { "Esc: close card" }
            }
        }
    }
}
