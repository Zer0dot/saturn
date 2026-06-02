use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::settings_modal::{GithubLogo, SettingsModal};
use super::ModalBackdrop;
use super::QUESTIONS_PANEL_ANCHOR_ID;
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::use_tick;
use crate::models::{
    AgentStatus, AskUserState, CurrentUserState, DispatcherState, GithubAuthState, GraphState,
    ToastKind, ToastState, UiState, WorkstreamState,
};
use crate::net::api;

/// Call `Element.hidePopover()` by id. No-op if the element doesn't exist
/// or isn't currently an open popover. Used by the toolbar's files-button
/// onclick to close the questions popover when swapping between the two.
fn hide_popover_by_id(id: &str) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let Some(elem) = doc.get_element_by_id(id) else {
        return;
    };
    let Ok(f) = js_sys::Reflect::get(&elem, &"hidePopover".into()) else {
        return;
    };
    if let Ok(func) = f.dyn_into::<js_sys::Function>() {
        let _ = func.call0(&elem);
    }
}

#[component]
pub fn Toolbar() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let workstreams = use_context::<Signal<WorkstreamState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    let ask_user = use_context::<Signal<AskUserState>>();
    let github_auth = use_context::<Signal<GithubAuthState>>();
    let mut dispatcher = use_context::<Signal<DispatcherState>>();

    let mut show_stop_all = use_signal(|| false);
    let mut show_clear_all = use_signal(|| false);
    let mut toasts = use_context::<Signal<ToastState>>();
    // In-flight gate for the dispatcher pause/resume POST. Local to the
    // toolbar; the spinner replaces the icon while the call is mid-flight.
    let mut dispatcher_busy = use_signal(|| false);
    let paused = dispatcher.read().paused;

    // Single read of `graph` so the component subscribes once and we don't
    // risk a transient .write() racing with the other reads as the file
    // grows. Stop-all live/executing counts target non-terminated agents.
    let (agent_count, message_count, live_count, executing_count) = {
        let g = graph.read();
        let mut live = 0u32;
        let mut executing = 0u32;
        for node in g.nodes.values() {
            if matches!(node.status, AgentStatus::Terminated) {
                continue;
            }
            live += 1;
            if matches!(node.status, AgentStatus::Executing) {
                executing += 1;
            }
        }
        (g.agent_count(), g.message_count(), live, executing)
    };
    let ws_count = workstreams.read().count();
    let display_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());

    rsx! {
        div {
            // 38px topbar per Saturn brief, blurred glass over a dark gradient.
            // `relative` so the corner brackets anchor here.
            class: "relative flex items-center justify-between px-4 bg-gray-800/85 backdrop-blur border-b border-gray-700 text-[14px] text-cream font-bold select-none z-[9999]",
            style: "height: 44px;",
            div {
                class: "flex items-center gap-5 whitespace-nowrap min-w-0 overflow-hidden",
                // Sidebar toggle
                button {
                    class: "text-mute hover:text-cream p-1 rounded transition-colors",
                    title: "Toggle nodes panel (N)",
                    onclick: move |_| {
                        let current = ui.read().sidebar_open;
                        ui.write().sidebar_open = !current;
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            d: "M3 5a1 1 0 011-1h12a1 1 0 110 2H4a1 1 0 01-1-1zM3 10a1 1 0 011-1h6a1 1 0 110 2H4a1 1 0 01-1-1zM3 15a1 1 0 011-1h12a1 1 0 110 2H4a1 1 0 01-1-1z",
                        }
                    }
                }
                // Brand: planet glyph + Saturn wordmark.
                div {
                    class: "flex items-center gap-2",
                    span { class: "saturn-glyph" }
                    span {
                        class: "text-cream text-[17px]",
                        style: "letter-spacing: 0.32em; font-weight: 800;",
                        "Saturn"
                    }
                }
                span { class: "w-px h-3.5 bg-gray-700" }
                Counter { label: "AGENTS", value: agent_count as i64 }
                span { class: "text-mute opacity-50", "·" }
                Counter { label: "MESSAGES", value: message_count as i64 }
                span { class: "text-mute opacity-50", "·" }
                Counter { label: "WORKSTREAMS", value: ws_count as i64 }
                if let Some(name) = display_name {
                    span { class: "w-px h-3.5 bg-gray-700" }
                    span {
                        class: "text-gold font-mono font-bold text-[14px]",
                        style: "letter-spacing: 0.08em;",
                        "@{name}"
                    }
                }
            }
            div {
                class: "flex items-center gap-2.5 whitespace-nowrap shrink-0",
                KbdHint { combo: "N", label: "nodes" }
                KbdHint { combo: "M", label: "chat" }
                KbdHint { combo: "D", label: "dev" }
                KbdHint { combo: "F", label: "fit" }
                KbdHint { combo: "⌘E", label: "search" }
                span { class: "w-px h-3.5 bg-gray-700 mx-1" }
                // Files panel toggle. Also closes the questions popover so
                // clicking files-when-questions-is-open swaps in one click
                // instead of requiring two (close, then open).
                button {
                    class: "text-mute hover:text-cream p-1 rounded transition-colors",
                    title: "Files received from agents",
                    onclick: move |_| {
                        hide_popover_by_id("questions-panel");
                        let current = ui.read().files_panel_open;
                        ui.write().files_panel_open = !current;
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            d: "M4 4a2 2 0 012-2h4.586A2 2 0 0112 2.586L15.414 6A2 2 0 0116 7.414V16a2 2 0 01-2 2H6a2 2 0 01-2-2V4zm2 6a1 1 0 011-1h6a1 1 0 110 2H7a1 1 0 01-1-1zm1 3a1 1 0 100 2h6a1 1 0 100-2H7z",
                        }
                    }
                }
                // Dispatcher pause / resume — frictionless single click (no
                // confirm). Pause is reversible and the banner makes the state
                // obvious. Optimistic local state update on POST response so
                // the UI doesn't wait for the SSE round-trip; the matching
                // `dispatcher.paused` / `.resumed` event arrives shortly after
                // and just re-asserts the same state (idempotent writes).
                button {
                    class: if paused {
                        "text-amber-400 hover:text-amber-300 p-1 rounded transition-colors disabled:opacity-60 disabled:cursor-not-allowed"
                    } else {
                        "text-gray-400 hover:text-white p-1 rounded transition-colors disabled:opacity-60 disabled:cursor-not-allowed"
                    },
                    title: if dispatcher_busy() {
                        if paused { "Resuming…".to_string() } else { "Pausing…".to_string() }
                    } else if paused {
                        "Resume dispatcher".to_string()
                    } else {
                        "Pause dispatcher (freezes new dispatch ticks, currently-running turns finish)".to_string()
                    },
                    disabled: dispatcher_busy(),
                    onclick: move |_| {
                        if dispatcher_busy() { return; }
                        dispatcher_busy.set(true);
                        let was_paused = dispatcher.read().paused;
                        wasm_bindgen_futures::spawn_local(async move {
                            if was_paused {
                                let result = api::resume_dispatcher().await;
                                // `try_write` in case the toolbar unmounted
                                // mid-call (extremely unlikely — toolbar is
                                // mounted for the app's lifetime once logged
                                // in — but mirrors the Stop pattern).
                                if let Ok(mut b) = dispatcher_busy.try_write() {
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
                                if let Ok(mut b) = dispatcher_busy.try_write() {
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
                    if dispatcher_busy() {
                        span { class: "inline-block animate-spin text-sm leading-none", "⟳" }
                    } else if paused {
                        // Play / resume triangle.
                        svg {
                            class: "w-4 h-4",
                            view_box: "0 0 20 20",
                            fill: "currentColor",
                            path { d: "M5 4l11 6-11 6V4z" }
                        }
                    } else {
                        // Pause — two vertical bars.
                        svg {
                            class: "w-4 h-4",
                            view_box: "0 0 20 20",
                            fill: "currentColor",
                            path { d: "M6 4h3v12H6zM11 4h3v12h-3z" }
                        }
                    }
                }
                // Stop-all — halts every non-terminated agent in one fan-out.
                // Disabled when there's nothing to stop. Opens a confirm modal
                // because canvas-wide halts are easy to misfire.
                button {
                    class: if live_count > 0 {
                        "text-gray-400 hover:text-red-400 p-1 rounded transition-colors"
                    } else {
                        "text-gray-700 p-1 rounded cursor-not-allowed"
                    },
                    title: if live_count > 0 {
                        format!("Stop all {live_count} active agents")
                    } else {
                        "No active agents to stop".to_string()
                    },
                    disabled: live_count == 0,
                    onclick: move |_| {
                        if live_count > 0 {
                            show_stop_all.set(true);
                        }
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        // Simple stop square — universal "halt" affordance.
                        path {
                            d: "M5 5h10v10H5z",
                        }
                    }
                }
                // Clear-all — drains every non-terminated agent's inbox in
                // one two-pass call. Cascade-aware (failed askers' callbacks
                // get notified, ephemeral forks may auto-terminate). Disabled
                // when there are no live agents to clear.
                button {
                    class: if live_count > 0 {
                        "text-gray-400 hover:text-red-400 p-1 rounded transition-colors"
                    } else {
                        "text-gray-700 p-1 rounded cursor-not-allowed"
                    },
                    title: if live_count > 0 {
                        format!("Clear every inbox on the canvas ({live_count} agents)")
                    } else {
                        "No live agents to clear".to_string()
                    },
                    disabled: live_count == 0,
                    onclick: move |_| {
                        if live_count > 0 {
                            show_clear_all.set(true);
                        }
                    },
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        // Trash glyph — reads as "wipe / drain". Distinct
                        // shape from Stop-all's solid square so they don't
                        // collide visually when sitting side by side.
                        path {
                            fill_rule: "evenodd",
                            d: "M8 3a1 1 0 00-1 1v1H4a1 1 0 100 2h12a1 1 0 100-2h-3V4a1 1 0 00-1-1H8zM5 8a1 1 0 011 1v7a2 2 0 002 2h4a2 2 0 002-2V9a1 1 0 112 0v7a4 4 0 01-4 4H8a4 4 0 01-4-4V9a1 1 0 011-1z",
                            clip_rule: "evenodd",
                        }
                    }
                }
                // Questions inbox badge
                {
                    let q_count = ask_user.read().pending.len();
                    let btn_class = if q_count > 0 {
                        "relative text-amber hover:text-gold p-1 rounded transition-colors"
                    } else {
                        "relative text-mute hover:text-cream p-1 rounded transition-colors"
                    };
                    rsx! {
                        button {
                            // Native popovertarget handles the open/close
                            // (more reliable than calling togglePopover() via
                            // Reflect — that method is recent and silently
                            // no-ops in older browsers). The onclick side
                            // effect just closes the files panel so swapping
                            // between the two happens in one click.
                            id: QUESTIONS_PANEL_ANCHOR_ID,
                            class: "{btn_class}",
                            title: "Pending questions",
                            popovertarget: "questions-panel",
                            popovertargetaction: "toggle",
                            onclick: move |_| {
                                ui.write().files_panel_open = false;
                            },
                            svg {
                                class: "w-4 h-4",
                                view_box: "0 0 20 20",
                                fill: "currentColor",
                                path {
                                    fill_rule: "evenodd",
                                    d: "M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-8-3a1 1 0 00-.867.5 1 1 0 11-1.731-1A3 3 0 0113 8a3.001 3.001 0 01-2 2.83V11a1 1 0 11-2 0v-1a1 1 0 011-1 1 1 0 100-2zm0 8a1 1 0 100-2 1 1 0 000 2z",
                                    clip_rule: "evenodd",
                                }
                            }
                            if q_count > 0 {
                                span {
                                    class: "absolute -top-1 -right-1 bg-amber text-bg text-[9px] font-bold rounded-full w-4 h-4 flex items-center justify-center",
                                    "{q_count}"
                                }
                            }
                        }
                    }
                }
                // GitHub connection indicator
                {
                    let gh = github_auth.read().clone();
                    let (visible, connected, tooltip) = match gh {
                        GithubAuthState::Connected { ref login, .. } => {
                            (true, true, format!("GitHub: @{login}"))
                        }
                        GithubAuthState::Disconnected => (
                            true,
                            false,
                            "GitHub not connected — click to connect".to_string(),
                        ),
                        GithubAuthState::NotConfigured | GithubAuthState::Unknown => {
                            (false, false, String::new())
                        }
                    };
                    rsx! {
                        if visible {
                            button {
                                class: if connected {
                                    "text-cream hover:text-gold p-1 rounded transition-colors"
                                } else {
                                    "text-mute hover:text-cream p-1 rounded transition-colors"
                                },
                                title: "{tooltip}",
                                onclick: move |_| {
                                    let mut ui_w = ui.write();
                                    ui_w.questions_panel_open = false;
                                    ui_w.settings_modal_open = true;
                                },
                                GithubLogo { size: 16 }
                            }
                        }
                    }
                }
                // Settings gear icon
                button {
                    class: "text-mute hover:text-cream p-1 rounded transition-colors",
                    title: "Settings",
                    onclick: move |_| ui.write().settings_modal_open = true,
                    svg {
                        class: "w-4 h-4",
                        view_box: "0 0 20 20",
                        fill: "currentColor",
                        path {
                            fill_rule: "evenodd",
                            d: "M11.49 3.17c-.38-1.56-2.6-1.56-2.98 0a1.532 1.532 0 01-2.286.948c-1.372-.836-2.942.734-2.106 2.106.54.886.062 2.042-.947 2.287-1.561.379-1.561 2.6 0 2.978a1.532 1.532 0 01.947 2.287c-.836 1.372.734 2.942 2.106 2.106a1.532 1.532 0 012.287.947c.379 1.561 2.6 1.561 2.978 0a1.533 1.533 0 012.287-.947c1.372.836 2.942-.734 2.106-2.106a1.533 1.533 0 01.947-2.287c1.561-.379 1.561-2.6 0-2.978a1.532 1.532 0 01-.947-2.287c.836-1.372-.734-2.942-2.106-2.106a1.532 1.532 0 01-2.287-.947zM10 13a3 3 0 100-6 3 3 0 000 6z",
                            clip_rule: "evenodd",
                        }
                    }
                }
            }
        }
        // Amber sticky strip directly below the toolbar when the dispatcher
        // is paused. Lives here (and not in App's chrome stack) so it stacks
        // naturally between toolbar and canvas without absolute positioning.
        if paused {
            PausedBanner {}
        }
        if ui.read().settings_modal_open {
            SettingsModal {
                on_close: move |_| ui.write().settings_modal_open = false,
            }
        }
        if show_stop_all() {
            StopAllModal {
                live_count,
                executing_count,
                on_close: move |_| show_stop_all.set(false),
                on_confirmed: move |resp: api::StopAllResponse| {
                    show_stop_all.set(false);
                    // "callback" matches the modal body + per-agent toast
                    // wording; the Saturn wire field is `obligations_failed_total`
                    // but operators think in "callbacks" / "questions."
                    let msg = if resp.obligations_failed_total > 0 {
                        format!(
                            "Stopped {} agent{} — {} pending callback{} failed",
                            resp.stopped,
                            if resp.stopped == 1 { "" } else { "s" },
                            resp.obligations_failed_total,
                            if resp.obligations_failed_total == 1 { "" } else { "s" },
                        )
                    } else {
                        format!(
                            "Stopped {} agent{}",
                            resp.stopped,
                            if resp.stopped == 1 { "" } else { "s" },
                        )
                    };
                    toasts.write().push(ToastKind::Info, msg);
                },
                on_error: move |e: String| {
                    show_stop_all.set(false);
                    report_api_error(&mut toasts, "Stop all", e);
                },
            }
        }
        if show_clear_all() {
            ClearAllModal {
                live_count,
                on_close: move |_| show_clear_all.set(false),
                on_confirmed: move |resp: api::ClearAllResponse| {
                    show_clear_all.set(false);
                    // Authoritative cascade counters come from the response;
                    // we build the toast incrementally so zero-count branches
                    // collapse cleanly (matches the inbox-clear toast pattern).
                    let mut parts = vec![format!(
                        "Cleared {} inbox{} — {} message{} deleted",
                        resp.agents_cleared,
                        if resp.agents_cleared == 1 { "" } else { "es" },
                        resp.messages_deleted_total,
                        if resp.messages_deleted_total == 1 { "" } else { "s" },
                    )];
                    let callbacks_failed = resp.outbound_callbacks_failed
                        + resp.awaiting_user_callbacks_failed
                        + resp.inbound_callbacks_failed;
                    if callbacks_failed > 0 {
                        parts.push(format!(
                            "{} callback{} failed",
                            callbacks_failed,
                            if callbacks_failed == 1 { "" } else { "s" },
                        ));
                    }
                    if resp.auto_terminated_forks > 0 {
                        parts.push(format!(
                            "{} fork{} terminated",
                            resp.auto_terminated_forks,
                            if resp.auto_terminated_forks == 1 { "" } else { "s" },
                        ));
                    }
                    toasts.write().push(ToastKind::Info, parts.join(" — "));
                },
                on_error: move |e: String| {
                    show_clear_all.set(false);
                    report_api_error(&mut toasts, "Clear all", e);
                },
            }
        }
    }
}

/// Confirm modal for canvas-wide Stop-all. Stays open during the API call and
/// shows a spinning button so the user gets feedback during the cascade.
/// Cancel/Esc/backdrop dismissal is gated against `stopping()` so the user
/// can't unmount the modal mid-call; success + error toasts fire from the
/// parent on completion, which then sets `show_stop_all = false`.
#[component]
fn StopAllModal(
    live_count: u32,
    executing_count: u32,
    on_close: EventHandler<()>,
    on_confirmed: EventHandler<api::StopAllResponse>,
    on_error: EventHandler<String>,
) -> Element {
    let mut stopping = use_signal(|| false);

    rsx! {
        ModalBackdrop {
            on_close: move |_| {
                if !stopping() {
                    on_close.call(());
                }
            },
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg p-5 max-w-md w-full mx-4 shadow-xl",
                h3 {
                    class: "text-base font-bold text-white mb-2",
                    "Stop all agents?"
                }
                p {
                    class: "text-sm text-gray-300 mb-3",
                    "This halts every active agent on the canvas — "
                    span { class: "text-white font-medium", "{live_count}" }
                    " total"
                    if executing_count > 0 {
                        ", "
                        span { class: "text-amber-400 font-medium", "{executing_count} currently executing" }
                    }
                    "."
                }
                p {
                    class: "text-xs text-gray-400 mb-4",
                    "Stop is recoverable — agents stay alive and return to idle. Pending callbacks they owe will fail; askers get notified."
                }
                div {
                    class: "flex justify-end gap-2",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-700 hover:bg-gray-600 text-white rounded disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: stopping(),
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-red-700 hover:bg-red-600 text-white rounded font-medium disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: stopping(),
                        onclick: move |_| {
                            if stopping() { return; }
                            stopping.set(true);
                            wasm_bindgen_futures::spawn_local(async move {
                                match api::stop_all().await {
                                    Ok(resp) => on_confirmed.call(resp),
                                    Err(e) => on_error.call(e),
                                }
                            });
                        },
                        if stopping() {
                            span { class: "inline-block animate-spin mr-1", "⟳" }
                            "Stopping…"
                        } else {
                            "Stop all"
                        }
                    }
                }
            }
        }
    }
}

/// Confirm modal for canvas-wide Clear-all. Mirrors StopAllModal — stays open
/// + spins during the two-pass API call (callbacks fail in pass 1, inboxes
/// drain in pass 2). Cancel/Esc/backdrop dismissal gated against `clearing()`.
/// Modal can't preview per-agent message counts (inbox state is lazy-loaded
/// on panel open) — the response toast carries the authoritative numbers.
#[component]
fn ClearAllModal(
    live_count: u32,
    on_close: EventHandler<()>,
    on_confirmed: EventHandler<api::ClearAllResponse>,
    on_error: EventHandler<String>,
) -> Element {
    let mut clearing = use_signal(|| false);

    rsx! {
        ModalBackdrop {
            on_close: move |_| {
                if !clearing() {
                    on_close.call(());
                }
            },
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg p-5 max-w-md w-full mx-4 shadow-xl",
                h3 {
                    class: "text-base font-bold text-white mb-2",
                    "Clear every inbox on the canvas?"
                }
                p {
                    class: "text-sm text-gray-300 mb-3",
                    "Drains the unprocessed inbox of "
                    span { class: "text-white font-medium", "{live_count}" }
                    " live agent"
                    if live_count != 1 { "s" }
                    "."
                }
                p {
                    class: "text-xs text-gray-400 mb-4",
                    "Pending callbacks across the canvas will fail — askers get notified and ephemeral forks may auto-terminate. The dispatcher keeps ticking; pair with Pause first if you need a clean snapshot."
                }
                div {
                    class: "flex justify-end gap-2",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-700 hover:bg-gray-600 text-white rounded disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: clearing(),
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-red-700 hover:bg-red-600 text-white rounded font-medium disabled:opacity-60 disabled:cursor-not-allowed",
                        disabled: clearing(),
                        onclick: move |_| {
                            if clearing() { return; }
                            clearing.set(true);
                            wasm_bindgen_futures::spawn_local(async move {
                                match api::clear_all().await {
                                    Ok(resp) => on_confirmed.call(resp),
                                    Err(e) => on_error.call(e),
                                }
                            });
                        },
                        if clearing() {
                            span { class: "inline-block animate-spin mr-1", "⟳" }
                            "Clearing…"
                        } else {
                            "Clear all"
                        }
                    }
                }
            }
        }
    }
}

/// Live "Dispatcher paused {elapsed}" strip rendered under the toolbar while
/// the dispatcher is frozen. Inline Resume button so the operator doesn't have
/// to hunt the toolbar icon. `use_tick(1_000)` only mounts while the banner is
/// visible — the timer goes away as soon as resume succeeds.
#[component]
fn PausedBanner() -> Element {
    let mut dispatcher = use_context::<Signal<DispatcherState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut busy = use_signal(|| false);
    let _tick = use_tick(1_000);

    let paused_since = dispatcher.read().paused_since;
    let elapsed = paused_since.map(|since| {
        let now = (js_sys::Date::now() / 1000.0) as i64;
        // Clamp negative deltas (clock skew / future timestamps) to 0 rather
        // than rendering "-3s" — the banner is supposed to feel calm.
        (now - since as i64).max(0) as u64
    });
    let elapsed_label = match elapsed {
        Some(secs) if secs < 60 => format!("{secs}s ago"),
        Some(secs) if secs < 3600 => format!("{}m {}s ago", secs / 60, secs % 60),
        Some(secs) if secs < 86400 => format!("{}h {}m ago", secs / 3600, (secs % 3600) / 60),
        Some(secs) => format!("{}d ago", secs / 86400),
        None => "just now".to_string(),
    };

    rsx! {
        div {
            class: "flex items-center justify-between gap-3 px-4 py-1.5 bg-amber-950/60 border-b border-amber-700/50 text-amber-200 text-xs",
            div {
                class: "flex items-center gap-2 min-w-0",
                // Pause glyph echoes the toolbar icon so the state link is obvious.
                svg {
                    class: "w-3.5 h-3.5 shrink-0",
                    view_box: "0 0 20 20",
                    fill: "currentColor",
                    path { d: "M6 4h3v12H6zM11 4h3v12h-3z" }
                }
                span {
                    class: "font-medium",
                    "Dispatcher paused {elapsed_label}"
                }
                span {
                    class: "text-amber-300/70 truncate",
                    "— agents won't pick up new work, schedules + watchers + auto-terminate are frozen"
                }
            }
            button {
                class: "shrink-0 text-xs px-2 py-0.5 bg-amber-800 hover:bg-amber-700 text-white rounded transition-colors disabled:opacity-60 disabled:cursor-not-allowed",
                disabled: busy(),
                onclick: move |_| {
                    if busy() { return; }
                    busy.set(true);
                    wasm_bindgen_futures::spawn_local(async move {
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
                    });
                },
                if busy() {
                    span { class: "inline-block animate-spin mr-1", "⟳" }
                    "Resuming…"
                } else {
                    "Resume"
                }
            }
        }
    }
}

/// Mono-caps `LABEL · value` counter used in the topbar.
#[component]
fn Counter(label: &'static str, value: i64) -> Element {
    rsx! {
        span {
            class: "flex items-center gap-1.5 font-mono text-[14px] font-bold",
            style: "letter-spacing: 0.18em;",
            span { class: "text-mute", "{label}" }
            span { class: "text-cream", "{value}" }
        }
    }
}

/// Faint `<kbd>`-style keyboard hint chip — mono cap key + lowercase label.
/// `combo` (not `key`) because `key` is a Dioxus-reserved prop name.
#[component]
fn KbdHint(combo: &'static str, label: &'static str) -> Element {
    rsx! {
        span {
            class: "flex items-center gap-1.5 text-mute text-[14px] font-bold",
            kbd {
                class: "font-mono text-[13px] font-bold text-cream bg-gray-700/40 border border-gray-700 rounded px-1.5 py-0.5",
                "{combo}"
            }
            span { "{label}" }
        }
    }
}
