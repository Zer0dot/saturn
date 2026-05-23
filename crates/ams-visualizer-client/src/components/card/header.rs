use dioxus::prelude::*;

use crate::helpers::color::{status_color, workstream_color};
use crate::models::{AgentStatus, GraphState, UiState};
use crate::net::api;

#[component]
pub fn CardHeader(
    title: String,
    role: String,
    status: AgentStatus,
    workstream: Option<String>,
    agent_id: String,
    compacting: bool,
    interrupted: bool,
    is_ephemeral: bool,
) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();

    let status_col = status_color(&status);
    let status_label = status.label();
    let ws_display = workstream.clone().unwrap_or_else(|| "none".to_string());
    let ws_color = workstream.as_ref().map(|ws| workstream_color(ws));

    let mut confirming_terminate = use_signal(|| false);
    let is_terminated = matches!(status, AgentStatus::Terminated);

    let terminate_id = agent_id.clone();
    let ask_id = agent_id.clone();

    rsx! {
        div {
            class: "p-3 border-b border-gray-700",
            div {
                class: "flex items-center justify-between mb-1",
                h3 {
                    class: "text-sm font-bold text-white",
                    "{title}"
                }
                div {
                    class: "flex items-center gap-1",
                    span {
                        class: "text-xs px-1.5 py-0.5 rounded",
                        style: "background-color: {status_col}; color: white;",
                        "{status_label}"
                    }
                    // Always render both badges, toggle via display — Dioxus 0.7
                    // VDOM workaround for conditional DOM elements.
                    span {
                        class: "text-xs px-1.5 py-0.5 rounded bg-red-600 text-white",
                        style: if interrupted { "" } else { "display: none;" },
                        "interrupted"
                    }
                    span {
                        class: "text-xs px-1.5 py-0.5 rounded bg-amber-600 text-white",
                        style: if compacting && !interrupted { "" } else { "display: none;" },
                        "compacting..."
                    }
                }
            }
            if !role.is_empty() {
                p { class: "text-xs text-gray-400 mb-1", "role: {role}" }
            }
            div {
                class: "flex items-center justify-between",
                div {
                    class: "text-xs text-gray-500",
                    "workstream: "
                    if let Some(ref color) = ws_color {
                        span { style: "color: {color};", "{ws_display}" }
                    } else {
                        span { "{ws_display}" }
                    }
                }

                div {
                    class: "flex items-center gap-1",
                    // Ephemeral forks are answer-only — `POST /agents/{id}/ask`
                    // rejects them with `target_is_ephemeral_fork`. Hide the
                    // affordance.
                    if !is_terminated && !is_ephemeral {
                        button {
                            class: "text-xs px-1.5 py-0.5 bg-gray-700 hover:bg-blue-700 text-gray-300 hover:text-white rounded transition-colors",
                            title: "Fork this agent to answer one question — target's history isn't touched.",
                            onclick: move |_| {
                                ui.write().ask_composer_target = Some(ask_id.clone());
                            },
                            "Ask one-off"
                        }
                    }

                    // Terminate button
                    if !is_terminated {
                        if confirming_terminate() {
                            div {
                                class: "flex items-center gap-1",
                                span { class: "text-xs text-red-400", "Terminate?" }
                                button {
                                    class: "text-xs px-1.5 py-0.5 bg-red-600 hover:bg-red-500 text-white rounded",
                                    onclick: move |_| {
                                        let id = terminate_id.clone();
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if api::terminate_agent(&id).await.is_ok() {
                                                let mut g = graph.write();
                                                if let Some(node) = g.nodes.get_mut(&id) {
                                                    node.status = AgentStatus::Terminated;
                                                    node.error_message = None;
                                                }
                                                drop(g);
                                                let mut ui_w = ui.write();
                                                if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                                    ui_w.selected_node = None;
                                                }
                                            }
                                        });
                                    },
                                    "Yes"
                                }
                                button {
                                    class: "text-xs px-1.5 py-0.5 bg-gray-600 hover:bg-gray-500 text-white rounded",
                                    onclick: move |_| confirming_terminate.set(false),
                                    "No"
                                }
                            }
                        } else {
                            button {
                                class: "text-xs px-1.5 py-0.5 bg-gray-700 hover:bg-red-700 text-gray-400 hover:text-white rounded transition-colors",
                                onclick: move |_| confirming_terminate.set(true),
                                "Terminate"
                            }
                        }
                    }
                }
            }
        }
    }
}
