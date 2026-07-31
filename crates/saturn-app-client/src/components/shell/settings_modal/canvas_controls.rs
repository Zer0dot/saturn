use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{DispatcherState, GraphState, ToastKind, ToastState, UiState};
use crate::net::api;

/// Dispatcher pause/resume + concurrency cap + Stop-all/Clear-all fan-outs
/// via `UiState` flags. Also closes this Settings modal on click — stacked
/// `ModalBackdrop`s each add a window Esc listener, so one Esc would
/// otherwise dismiss both.
#[component]
pub fn CanvasControlsSection() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    // Single read shared by both fan-out buttons for gating + tooltips.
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
                "Pause the dispatcher, cap how many agents run at once, or run a canvas-wide halt or inbox clear."
            }
            PauseRow {}
            ConcurrencyRow {}
            div {
                class: "flex gap-2",
                StopAllButton { live_count }
                ClearAllButton { live_count }
            }
        }
    }
}

/// Refetch the authoritative cap after any mutation; local signals may be
/// dead if the modal unmounted mid-flight — try_write only.
async fn refetch_cap(
    mut cap: Signal<Option<api::DispatcherCapResponse>>,
    mut cap_input: Signal<String>,
) {
    if let Ok(fresh) = api::fetch_dispatcher_cap().await {
        if let Ok(mut i) = cap_input.try_write() {
            *i = fresh.value.to_string();
        }
        if let Ok(mut c) = cap.try_write() {
            *c = Some(fresh);
        }
    }
}

/// Dispatcher concurrency cap. Saves apply on the next dispatcher tick;
/// Reset reverts to the saturn.toml value.
#[component]
fn ConcurrencyRow() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let cap = use_signal(|| None::<api::DispatcherCapResponse>);
    let cap_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut resetting = use_signal(|| false);

    // Fetch on modal open; no reactive reads — runs once per mount.
    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            refetch_cap(cap, cap_input).await;
        });
    });

    let mut do_save = move || {
        if saving() {
            return;
        }
        let parsed = cap_input
            .read()
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1);
        let Some(value) = parsed else {
            toasts.write().push(
                ToastKind::Error,
                "Cap must be an integer of at least 1".to_string(),
            );
            return;
        };
        saving.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_dispatcher_cap(value).await {
                Ok(()) => toasts.write().push(
                    ToastKind::Success,
                    format!("Concurrency cap set to {value}"),
                ),
                Err(e) => report_api_error(&mut toasts, "Set concurrency cap", e),
            }
            refetch_cap(cap, cap_input).await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    let on_reset = move |_| {
        if resetting() {
            return;
        }
        resetting.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::clear_dispatcher_cap().await {
                Ok(()) => toasts.write().push(
                    ToastKind::Success,
                    "Concurrency cap reset to config default".to_string(),
                ),
                Err(e) => report_api_error(&mut toasts, "Reset concurrency cap", e),
            }
            refetch_cap(cap, cap_input).await;
            if let Ok(mut r) = resetting.try_write() {
                *r = false;
            }
        });
    };

    let loaded = cap.read().clone();

    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            div {
                class: "flex items-center justify-between",
                span { class: "text-xs text-cream", "Concurrency cap" }
                if let Some(ref c) = loaded {
                    if c.value != c.config_default {
                        button {
                            class: "text-[11px] px-2 py-0.5 rounded text-mute hover:text-cream hover:bg-gray-800 disabled:opacity-50",
                            disabled: resetting(),
                            onclick: on_reset,
                            if resetting() { "Resetting…" } else { "Reset to {c.config_default}" }
                        }
                    } else {
                        span { class: "text-[10px] text-gray-500", "config default" }
                    }
                }
            }
            div {
                class: "flex gap-2",
                input {
                    r#type: "number",
                    min: "1",
                    step: "1",
                    class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                    value: "{cap_input.read()}",
                    oninput: {
                        let mut cap_input = cap_input;
                        move |evt: FormEvent| cap_input.set(evt.value())
                    },
                    onkeydown: move |evt: KeyboardEvent| {
                        if evt.key() == Key::Enter {
                            evt.prevent_default();
                            do_save();
                        }
                    },
                }
                button {
                    class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50 flex-shrink-0",
                    class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving() || loaded.is_none(),
                    onclick: move |_| do_save(),
                    if saving() { "Saving…" } else { "Save" }
                }
            }
        }
    }
}

/// Dispatcher pause/resume. Optimistic local write on POST response so the UI
/// doesn't wait for the SSE echo, which re-asserts the same state.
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
