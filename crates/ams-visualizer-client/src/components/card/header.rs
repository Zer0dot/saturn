use dioxus::prelude::*;

use crate::helpers::color::{status_color, workstream_color};
use crate::helpers::errors::report_api_error;
use crate::models::{AgentStatus, GraphState, ToastKind, ToastState, UiState};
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
    let mut stopping = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();
    let is_terminated = matches!(status, AgentStatus::Terminated);
    // Errored agents are halted but recoverable via the Retry banner — Stop
    // would just toast "Already idle" since `was_executing` is false; hide it
    // so the user reaches for Retry instead. Ephemeral forks are one-turn
    // answer-only; Stop on a fork would fail its spawn callback unexpectedly.
    let stop_visible = !is_terminated
        && !is_ephemeral
        && !matches!(status, AgentStatus::Errored);

    let terminate_id = agent_id.clone();
    let stop_id = agent_id.clone();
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

                    // Stop button — halts current turn without terminating.
                    // Hidden on terminated / errored / ephemeral agents (see
                    // `stop_visible` above for why). Single-click (no confirm)
                    // — unlike terminate, stop is recoverable.
                    if stop_visible {
                        button {
                            class: "text-xs px-1.5 py-0.5 bg-gray-700 hover:bg-amber-700 text-gray-300 hover:text-white rounded transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            disabled: stopping(),
                            title: if stopping() { "Stopping…" } else { "Halt current turn (agent stays alive, returns to idle)" },
                            onclick: move |_| {
                                if stopping() { return; }
                                stopping.set(true);
                                let id = stop_id.clone();
                                wasm_bindgen_futures::spawn_local(async move {
                                    let result = api::stop_agent(&id).await;
                                    // `try_write` instead of `.set()`: if the
                                    // CardHeader unmounted while the await was
                                    // pending (user closed the agent panel
                                    // via M, terminated the agent, etc.) the
                                    // signal storage is gone and `.set()` would
                                    // panic. Toast still fires either way —
                                    // it's wired to an app-lifetime context.
                                    if let Ok(mut s) = stopping.try_write() {
                                        *s = false;
                                    }
                                    match result {
                                        Ok(resp) => {
                                            let msg = if !resp.was_executing {
                                                "Already idle".to_string()
                                            } else if resp.obligations_failed > 0 {
                                                format!(
                                                    "Stopped — {} pending callback{} failed",
                                                    resp.obligations_failed,
                                                    if resp.obligations_failed == 1 { "" } else { "s" },
                                                )
                                            } else {
                                                "Stopped".to_string()
                                            };
                                            toasts.write().push(ToastKind::Info, msg);
                                        }
                                        Err(e) => {
                                            report_api_error(&mut toasts, "Stop agent", e);
                                        }
                                    }
                                });
                            },
                            if stopping() {
                                span { class: "inline-block animate-spin", "⟳" }
                            } else {
                                "Stop"
                            }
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
