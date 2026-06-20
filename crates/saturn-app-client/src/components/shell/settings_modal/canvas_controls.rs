use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{DispatcherState, GraphState, ToastState, UiState};
use crate::net::api;

/// Canvas-wide controls folded out of the toolbar to keep the top bar clean:
/// pause/resume the dispatcher and the two destructive fan-outs (Stop-all,
/// Clear-all inboxes). The fan-outs open their confirm modals via `UiState`
/// flags; clicking one also closes this Settings modal so the confirm modal
/// (rendered at the toolbar root) is the only modal mounted — two stacked
/// `ModalBackdrop`s would each register a window Esc listener and a single
/// Esc would dismiss both layers at once.
#[component]
pub fn CanvasControlsSection() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    // Single read so both fan-out buttons share one `graph` subscription;
    // `live_count == 0` gates them and labels their tooltips.
    let (live_count, _) = graph.read().live_executing_counts();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Canvas Controls"
            }
            p {
                class: "text-xs text-gray-500",
                "Pause the dispatcher, or run a canvas-wide halt or inbox clear."
            }
            PauseRow {}
            div {
                class: "flex gap-2",
                StopAllButton { live_count }
                ClearAllButton { live_count }
            }
        }
    }
}

/// Dispatcher pause/resume. Mirrors the former toolbar button: optimistic
/// local write on POST response so the UI doesn't wait for the SSE echo (the
/// matching `dispatcher.paused`/`.resumed` event re-asserts the same state).
#[component]
fn PauseRow() -> Element {
    let mut dispatcher = use_context::<Signal<DispatcherState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut busy = use_signal(|| false);
    let paused = dispatcher.read().paused;

    rsx! {
        button {
            class: "w-full text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-2",
            class: if paused {
                "border-gold text-gold bg-gold/10 hover:bg-gold/20"
            } else {
                "border-gray-700 text-mute hover:text-cream hover:border-gray-600"
            },
            disabled: busy(),
            onclick: move |_| {
                if busy() { return; }
                busy.set(true);
                let was_paused = dispatcher.read().paused;
                wasm_bindgen_futures::spawn_local(async move {
                    if was_paused {
                        let result = api::resume_dispatcher().await;
                        if let Ok(mut b) = busy.try_write() {
                            *b = false;
                        }
                        match result {
                            Ok(()) => {
                                if let Ok(mut d) = dispatcher.try_write() {
                                    d.paused = false;
                                    d.paused_since = None;
                                }
                            }
                            Err(e) => report_api_error(&mut toasts, "Resume dispatcher", e),
                        }
                    } else {
                        let result = api::pause_dispatcher().await;
                        if let Ok(mut b) = busy.try_write() {
                            *b = false;
                        }
                        match result {
                            Ok(status) => {
                                if let Ok(mut d) = dispatcher.try_write() {
                                    d.paused = status.paused;
                                    d.paused_since = status.paused_since;
                                }
                            }
                            Err(e) => report_api_error(&mut toasts, "Pause dispatcher", e),
                        }
                    }
                });
            },
            if busy() {
                span { class: "inline-block animate-spin", "⟳" }
                if paused { "Resuming…" } else { "Pausing…" }
            } else if paused {
                svg {
                    class: "w-3.5 h-3.5",
                    view_box: "0 0 20 20",
                    fill: "currentColor",
                    path { d: "M5 4l11 6-11 6V4z" }
                }
                "Resume dispatcher"
            } else {
                svg {
                    class: "w-3.5 h-3.5",
                    view_box: "0 0 20 20",
                    fill: "currentColor",
                    path { d: "M6 4h3v12H6zM11 4h3v12h-3z" }
                }
                "Pause dispatcher"
            }
        }
    }
}

#[component]
fn StopAllButton(live_count: u32) -> Element {
    let mut ui = use_context::<Signal<UiState>>();

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50",
            class: if live_count > 0 {
                "border-rose-900 text-rose-300 hover:text-rose-200 hover:bg-rose-900/40"
            } else {
                "border-gray-800 text-gray-600 cursor-not-allowed"
            },
            disabled: live_count == 0,
            title: if live_count > 0 {
                format!("Stop all {live_count} active agents")
            } else {
                "No active agents to stop".to_string()
            },
            onclick: move |_| {
                if live_count > 0 {
                    let mut w = ui.write();
                    w.settings_modal_open = false;
                    w.confirm_stop_all = true;
                }
            },
            "Stop all agents"
        }
    }
}

#[component]
fn ClearAllButton(live_count: u32) -> Element {
    let mut ui = use_context::<Signal<UiState>>();

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50",
            class: if live_count > 0 {
                "border-rose-900 text-rose-300 hover:text-rose-200 hover:bg-rose-900/40"
            } else {
                "border-gray-800 text-gray-600 cursor-not-allowed"
            },
            disabled: live_count == 0,
            title: if live_count > 0 {
                format!("Clear every inbox on the canvas ({live_count} agents)")
            } else {
                "No live agents to clear".to_string()
            },
            onclick: move |_| {
                if live_count > 0 {
                    let mut w = ui.write();
                    w.settings_modal_open = false;
                    w.confirm_clear_all = true;
                }
            },
            "Clear all inboxes"
        }
    }
}
