use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::settings_modal::SettingsModal;
use super::ModalBackdrop;
use super::QUESTIONS_PANEL_ANCHOR_ID;
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::use_tick;
use crate::models::{
    Action, AskUserState, CurrentUserState, DispatcherState, GraphState, Keymap, ToastKind,
    ToastState, UiState,
};
use crate::net::api;

/// Calls `Element.hidePopover()` by id; no-op if missing or not open.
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

/// `n noun`, with the plural form unless `n` is exactly one.
fn counted(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn stop_all_toast(resp: &api::StopAllResponse) -> String {
    // UI says "callback" for wire's obligations_failed_total.
    let mut msg = format!("Stopped {}", counted(resp.stopped, "agent", "agents"));
    if resp.obligations_failed_total > 0 {
        let failed = resp.obligations_failed_total;
        msg += &format!(
            " — {} failed",
            counted(failed, "pending callback", "pending callbacks"),
        );
    }
    msg
}

/// Zero-count tail clauses are left out.
fn clear_all_toast(resp: &api::ClearAllResponse) -> String {
    let mut parts = vec![format!(
        "Cleared {} — {} deleted",
        counted(resp.agents_cleared, "inbox", "inboxes"),
        counted(resp.messages_deleted_total, "message", "messages"),
    )];
    let callbacks_failed = resp.outbound_callbacks_failed
        + resp.awaiting_user_callbacks_failed
        + resp.inbound_callbacks_failed;
    if callbacks_failed > 0 {
        parts.push(format!(
            "{} failed",
            counted(callbacks_failed, "callback", "callbacks")
        ));
    }
    if resp.auto_terminated_forks > 0 {
        parts.push(format!(
            "{} terminated",
            counted(resp.auto_terminated_forks, "fork", "forks")
        ));
    }
    parts.join(" — ")
}

#[component]
pub fn Toolbar() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    let ask_user = use_context::<Signal<AskUserState>>();
    let dispatcher = use_context::<Signal<DispatcherState>>();

    let mut toasts = use_context::<Signal<ToastState>>();
    let paused = dispatcher.read().paused;
    let display_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());

    // Hint chips mirror current keybindings; rebinding in Settings updates them.
    let keymap = use_context::<Signal<Keymap>>();
    let hints = [
        (Action::ToggleNodesSidebar, "agents"),
        (Action::ToggleAgentPanel, "chat"),
        (Action::ToggleDevPanel, "dev"),
        (Action::FitToViewport, "fit"),
        (Action::ToggleAgentLauncher, "search"),
        (Action::CreateAgent, "create"),
    ]
    .map(|(action, label)| (keymap.read().binding(action).display(), label));

    // Only these flags re-render the bar; `UiState` changes at drag rate.
    let flags = use_memo(move || {
        let ui = ui.read();
        (
            ui.show_hotkey_hints,
            ui.settings_modal_open,
            ui.confirm_stop_all,
            ui.confirm_clear_all,
        )
    });
    let (show_hotkey_hints, settings_open, confirm_stop_all, confirm_clear_all) = flags();

    rsx! {
        div {
            // Blurred-glass topbar; `relative` anchors corner brackets, centers content.
            class: "relative flex items-center justify-between px-4 bg-gray-800/85 backdrop-blur border-b border-gray-700 text-[14px] text-cream font-bold select-none z-[9999]",
            style: "height: 40px;",
            div {
                class: "flex items-center gap-5 whitespace-nowrap min-w-0 overflow-hidden",
                div {
                    class: "flex items-center gap-2",
                    span { class: "saturn-glyph" }
                    span {
                        class: "text-cream text-[17px]",
                        style: "letter-spacing: 0.32em; font-weight: 800;",
                        "Saturn"
                    }
                }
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
                if show_hotkey_hints {
                    for (combo, label) in hints {
                        KbdHint { combo, label }
                    }
                    span { class: "w-px h-3.5 bg-gray-700 mx-1" }
                }
                // Files toggle; also closes the questions popover (one click, not two).
                button {
                    class: "text-mute hover:text-cream p-1 rounded transition-colors",
                    title: "Files received from agents",
                    onclick: move |_| {
                        hide_popover_by_id("questions-panel");
                        let current = ui.peek().files_panel_open;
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
                {
                    let user_id = current_user
                        .read()
                        .user
                        .as_ref()
                        .map(|user| user.id.clone());
                    let q_count = ask_user
                        .read()
                        .questions_for_user(user_id.as_deref())
                        .len();
                    let btn_class = if q_count > 0 {
                        "relative text-amber hover:text-gold p-1 rounded transition-colors"
                    } else {
                        "relative text-mute hover:text-cream p-1 rounded transition-colors"
                    };
                    rsx! {
                        button {
                            // popovertarget (not JS togglePopover, no-ops on old
                            // browsers) opens/closes; onclick just shuts the files panel.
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
        // Lives here (not App's chrome stack) so it stacks without absolute positioning.
        if paused {
            PausedBanner {}
        }
        if settings_open {
            SettingsModal {
                on_close: move |_| ui.write().settings_modal_open = false,
            }
        }
        if confirm_stop_all {
            StopAllModal {
                on_close: move |_| ui.write().confirm_stop_all = false,
                on_confirmed: move |resp: api::StopAllResponse| {
                    ui.write().confirm_stop_all = false;
                    toasts.write().push(ToastKind::Info, stop_all_toast(&resp));
                },
                on_error: move |e: String| {
                    ui.write().confirm_stop_all = false;
                    report_api_error(&mut toasts, "Stop all", e);
                },
            }
        }
        if confirm_clear_all {
            ClearAllModal {
                on_close: move |_| ui.write().confirm_clear_all = false,
                on_confirmed: move |resp: api::ClearAllResponse| {
                    ui.write().confirm_clear_all = false;
                    toasts.write().push(ToastKind::Info, clear_all_toast(&resp));
                },
                on_error: move |e: String| {
                    ui.write().confirm_clear_all = false;
                    report_api_error(&mut toasts, "Clear all", e);
                },
            }
        }
    }
}

/// Confirm modal for canvas-wide Stop-all; spins during the API call.
/// Gated on `stopping()` (no mid-call unmount); parent handles toast + close.
#[component]
fn StopAllModal(
    on_close: EventHandler<()>,
    on_confirmed: EventHandler<api::StopAllResponse>,
    on_error: EventHandler<String>,
) -> Element {
    let mut stopping = use_signal(|| false);
    let (live_count, executing_count) = use_context::<Signal<GraphState>>()
        .read()
        .live_executing_counts();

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

/// Confirm modal for canvas-wide Clear-all; two-pass API (callbacks fail,
/// then inboxes drain). Counts are lazy-loaded, so the toast reports after.
#[component]
fn ClearAllModal(
    on_close: EventHandler<()>,
    on_confirmed: EventHandler<api::ClearAllResponse>,
    on_error: EventHandler<String>,
) -> Element {
    let mut clearing = use_signal(|| false);
    let (live_count, _) = use_context::<Signal<GraphState>>()
        .read()
        .live_executing_counts();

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

/// Live "Dispatcher paused {elapsed}" strip with an inline Resume button.
/// `use_tick(1_000)` only runs while mounted — timer stops on resume.
#[component]
fn PausedBanner() -> Element {
    let mut dispatcher = use_context::<Signal<DispatcherState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut busy = use_signal(|| false);
    let _tick = use_tick(1_000);

    let paused_since = dispatcher.read().paused_since;
    let elapsed = paused_since.map(|since| {
        let now = (js_sys::Date::now() / 1000.0) as i64;
        // Clamp negative deltas (clock skew) to 0 instead of showing "-3s".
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

/// Faint `<kbd>`-style keyboard hint chip — mono cap key + lowercase label.
/// `combo` (not `key`) because `key` is a Dioxus-reserved prop name.
#[component]
fn KbdHint(combo: String, label: &'static str) -> Element {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_all_toast_counts_agents_and_failed_callbacks() {
        for (stopped, failed, want) in [
            (0, 0, "Stopped 0 agents"),
            (1, 0, "Stopped 1 agent"),
            (2, 1, "Stopped 2 agents — 1 pending callback failed"),
            (1, 3, "Stopped 1 agent — 3 pending callbacks failed"),
        ] {
            let resp = api::StopAllResponse {
                stopped,
                obligations_failed_total: failed,
            };
            assert_eq!(stop_all_toast(&resp), want);
        }
    }

    #[test]
    fn clear_all_toast_omits_zero_count_clauses() {
        // (inboxes, messages, [outbound, awaiting user, inbound], forks)
        for (inboxes, messages, [out, user, inb], forks, want) in [
            (0, 0, [0, 0, 0], 0, "Cleared 0 inboxes — 0 messages deleted"),
            (1, 1, [0, 0, 0], 0, "Cleared 1 inbox — 1 message deleted"),
            (
                2,
                5,
                [1, 0, 0],
                1,
                "Cleared 2 inboxes — 5 messages deleted — 1 callback failed — 1 fork terminated",
            ),
            (
                1,
                2,
                [1, 1, 1],
                2,
                "Cleared 1 inbox — 2 messages deleted — 3 callbacks failed — 2 forks terminated",
            ),
        ] {
            let resp = api::ClearAllResponse {
                agents_cleared: inboxes,
                messages_deleted_total: messages,
                outbound_callbacks_failed: out,
                awaiting_user_callbacks_failed: user,
                inbound_callbacks_failed: inb,
                auto_terminated_forks: forks,
            };
            assert_eq!(clear_all_toast(&resp), want);
        }
    }
}
