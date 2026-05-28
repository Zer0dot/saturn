use dioxus::prelude::*;

use crate::helpers::color::workstream_color;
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

    // Saturn status pill — color-tinted text + faint matching border + low-op
    // bg. Replaces the previous full-saturation bg with white text (which
    // looked illegible with the cream `idle` color after the Phase 2 palette
    // shift — `bg: cream + text: white` had ~1.0:1 contrast).
    let (status_text_col, status_border_col, status_bg_col) = match status {
        AgentStatus::Idle => (
            "#ede4c8",
            "rgba(237,228,200,0.30)",
            "rgba(237,228,200,0.06)",
        ),
        AgentStatus::Executing => ("#e89a3c", "rgba(232,154,60,0.40)", "rgba(232,154,60,0.10)"),
        AgentStatus::Errored => ("#ff9a3c", "rgba(255,154,60,0.50)", "rgba(255,154,60,0.12)"),
        AgentStatus::Terminated => (
            "#7c8699",
            "rgba(124,134,153,0.30)",
            "rgba(124,134,153,0.06)",
        ),
    };
    let status_label = status.label().to_uppercase();
    let status_style = format!(
        "color: {status_text_col}; border-color: {status_border_col}; background-color: {status_bg_col};"
    );

    let ws_display = workstream
        .clone()
        .unwrap_or_else(|| "none".to_string())
        .to_uppercase();
    let ws_color = workstream.as_ref().map(|ws| workstream_color(ws));

    let mut confirming_terminate = use_signal(|| false);
    let mut stopping = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();
    let is_terminated = matches!(status, AgentStatus::Terminated);
    // Errored agents are halted but recoverable via the Retry banner — Stop
    // would just toast "Already idle" since `was_executing` is false; hide it
    // so the user reaches for Retry instead. Ephemeral forks are one-turn
    // answer-only; Stop on a fork would fail its spawn callback unexpectedly.
    let stop_visible = !is_terminated && !is_ephemeral && !matches!(status, AgentStatus::Errored);

    let terminate_id = agent_id.clone();
    let stop_id = agent_id.clone();
    let ask_id = agent_id.clone();

    rsx! {
        div {
            class: "px-4 py-3 border-b border-gray-700",

            // Row 1 — avatar + agent title + status pill on the right.
            div {
                class: "flex items-center justify-between gap-2 mb-1.5",
                div {
                    class: "flex items-center gap-2.5 min-w-0",
                    // Cream avatar dot — Saturn brief: 28px circle next to name.
                    span {
                        class: "shrink-0 inline-block w-2.5 h-2.5 bg-cream",
                        style: "border-radius: 50%;",
                    }
                    h3 {
                        class: "text-[15px] text-cream font-semibold truncate",
                        style: "letter-spacing: 0.01em;",
                        "{title}"
                    }
                }
                div {
                    class: "flex items-center gap-1.5 shrink-0",
                    // Saturn status pill.
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: "letter-spacing: 0.18em; border-radius: 2px; {status_style}",
                        "{status_label}"
                    }
                    // Interrupted / compacting badges — Saturn pills, always
                    // rendered with display:none toggling (Dioxus 0.7 VDOM
                    // workaround per existing comments).
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: if interrupted {
                            "letter-spacing: 0.18em; border-radius: 2px; color: #ff9a3c; border-color: rgba(255,154,60,0.5); background-color: rgba(255,154,60,0.12);"
                        } else { "display: none;" },
                        "INTERRUPTED"
                    }
                    span {
                        class: "px-2 py-0.5 font-mono text-[10px] font-bold border",
                        style: if compacting && !interrupted {
                            "letter-spacing: 0.18em; border-radius: 2px; color: #e89a3c; border-color: rgba(232,154,60,0.5); background-color: rgba(232,154,60,0.12);"
                        } else { "display: none;" },
                        "COMPACTING"
                    }
                }
            }

            // Row 2 — optional role line (mute mono caps).
            if !role.is_empty() {
                p {
                    class: "font-mono text-[10px] text-mute mb-1.5",
                    style: "letter-spacing: 0.12em;",
                    "ROLE · "
                    span { class: "text-cream/80", "{role.to_uppercase()}" }
                }
            }

            // Row 3 — workstream tag + ask/terminate actions.
            div {
                class: "flex items-center justify-between gap-2",
                div {
                    class: "font-mono text-[10px] text-mute min-w-0",
                    style: "letter-spacing: 0.12em;",
                    "WS · "
                    if let Some(ref color) = ws_color {
                        span { style: "color: {color};", "{ws_display}" }
                    } else {
                        span { class: "text-mute/70", "{ws_display}" }
                    }
                }

                div {
                    class: "flex items-center gap-1.5 shrink-0",
                    // Ephemeral forks are answer-only — POST /agents/{id}/ask
                    // rejects them. Hide the affordance.
                    if !is_terminated && !is_ephemeral {
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-gold hover:border-gold/50 transition-colors",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
                            title: "Switch to the ASKED tab — ask a one-off question; the target's history isn't touched.",
                            onclick: move |_| {
                                let mut u = ui.write();
                                u.card_mut(&ask_id).tab = Some("asked".to_string());
                                u.agent_panel_open = true;
                            },
                            "ASK"
                        }
                    }

                    // Stop button — halts current turn without terminating.
                    // Hidden on terminated / errored / ephemeral agents (see
                    // `stop_visible` above for why). Single-click (no confirm)
                    // — unlike terminate, stop is recoverable. Saturn-styled
                    // to match the ASK button's mono-caps ghost voice.
                    if stop_visible {
                        button {
                            class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-amber hover:border-amber/50 transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                            style: "letter-spacing: 0.18em; border-radius: 2px;",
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
                                "STOP"
                            }
                        }
                    }

                    // Terminate button.
                    if !is_terminated {
                        if confirming_terminate() {
                            div {
                                class: "flex items-center gap-1",
                                span {
                                    class: "font-mono text-[10px] font-bold",
                                    style: "letter-spacing: 0.18em; color: #ff9a3c;",
                                    "TERMINATE?"
                                }
                                button {
                                    class: "font-mono text-[10px] font-bold px-2 py-1 text-bg",
                                    style: "letter-spacing: 0.18em; border-radius: 2px; background-color: #ff9a3c;",
                                    onclick: move |_| {
                                        let id = terminate_id.clone();
                                        wasm_bindgen_futures::spawn_local(async move {
                                            if api::terminate_agent(&id).await.is_ok() {
                                                let mut g = graph.write();
                                                if let Some(node) = g.nodes.get_mut(&id) {
                                                    let prev = node.status.label();
                                                    node.status = AgentStatus::Terminated;
                                                    node.error_message = None;
                                                    crate::trace!(
                                                        "[status] header-terminate id={} {} -> terminated (optimistic)",
                                                        id,
                                                        prev
                                                    );
                                                }
                                                drop(g);
                                                let mut ui_w = ui.write();
                                                if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                                                    ui_w.selected_node = None;
                                                }
                                            }
                                        });
                                    },
                                    "YES"
                                }
                                button {
                                    class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:text-cream transition-colors",
                                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                                    onclick: move |_| confirming_terminate.set(false),
                                    "NO"
                                }
                            }
                        } else {
                            button {
                                class: "font-mono text-[10px] font-bold px-2 py-1 border border-gray-700 text-mute hover:border-hot/50 transition-colors",
                                style: "letter-spacing: 0.18em; border-radius: 2px;",
                                onclick: move |_| confirming_terminate.set(true),
                                "TERMINATE"
                            }
                        }
                    }
                }
            }
        }
    }
}
