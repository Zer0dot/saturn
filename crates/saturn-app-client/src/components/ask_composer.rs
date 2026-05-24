//! User-as-asker ephemeral question composer modal.
//!
//! Opens when `UiState.ask_composer_target = Some(agent_id)`. Posts to
//! `POST /agents/{id}/ask`; the response arrives via the existing
//! `user.callback_fulfilled` SSE event surfaced as a toast.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::shell::ModalBackdrop;
use crate::helpers::errors;
use crate::models::{GraphState, ToastKind, ToastState, UiState};
use crate::net::api;

const TEXTAREA_ID: &str = "ask-composer-textarea";

#[component]
pub fn AskComposer() -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let target_id = match ui.read().ask_composer_target.clone() {
        Some(id) => id,
        None => return rsx! {},
    };

    let target_title = graph
        .read()
        .nodes
        .get(&target_id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| target_id.clone());

    let mut question = use_signal(String::new);
    let mut options_raw = use_signal(String::new);
    let mut submitting = use_signal(|| false);

    // Stale-hook reset: AskComposer is mounted unconditionally in main.rs and
    // returns early when no target is set, so the component instance is reused
    // across opens for different agents. Without this reset the question/options
    // signals would carry over a previous draft. Same pattern as HistoryView
    // and AgentCard — see CLAUDE.md "Component Reuse & Stale Hooks".
    let mut current_target = use_signal(|| None::<String>);
    if current_target.read().as_deref() != Some(target_id.as_str()) {
        question.set(String::new());
        options_raw.set(String::new());
        submitting.set(false);
        current_target.set(Some(target_id.clone()));
    }

    // Focus the textarea after the modal mounts. `autofocus` is unreliable in
    // Dioxus 0.7 for newly-mounted elements (see agent_launcher.rs), so we
    // schedule the focus via rAF after the vdom commits.
    use_effect(move || {
        // Re-fire focus when the target changes by reading the tracker.
        let _ = current_target.read();
        let cb = wasm_bindgen::closure::Closure::once(move || {
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(TEXTAREA_ID))
            {
                if let Ok(area) = el.dyn_into::<web_sys::HtmlTextAreaElement>() {
                    let _ = area.focus();
                }
            }
        });
        if let Some(win) = web_sys::window() {
            let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
    });

    let close_btn = move |_| {
        ui.write().ask_composer_target = None;
    };
    let close_backdrop = move |_| {
        ui.write().ask_composer_target = None;
    };

    // Submit logic is invoked from two places (button click + Enter keydown).
    // Inlined twice rather than factored, because the closure captures `FnMut`
    // signal writes and can't be shared (Signal::set is &mut self). Keep the
    // two copies tight and identical.
    let submit_click_target_id = target_id.clone();
    let submit_click_target_title = target_title.clone();
    let submit_click = move |_| {
        let q = question.read().trim().to_string();
        if q.is_empty() || submitting() {
            return;
        }
        let options: Vec<String> = options_raw
            .read()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        submitting.set(true);
        let target_for_async = submit_click_target_id.clone();
        let title_for_toast = submit_click_target_title.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = api::ask_agent(&target_for_async, &q, &options).await;
            // Always clear `submitting` before branching so a future panic in
            // either arm can't strand the flag at true.
            submitting.set(false);
            match result {
                Ok(_) => {
                    toasts
                        .write()
                        .push(ToastKind::Info, format!("Asked {title_for_toast}…"));
                    // Clear the draft so reopening the composer for the same
                    // agent gives a fresh form. Without this, the previously-
                    // submitted question reappears (stale-hook tracker matches
                    // the unchanged target id and skips the reset path).
                    question.set(String::new());
                    options_raw.set(String::new());
                    ui.write().ask_composer_target = None;
                }
                Err(e) => {
                    errors::report_api_error(&mut toasts, "Ask agent", e);
                }
            }
        });
    };

    let submit_kbd_target_id = target_id.clone();
    let submit_kbd_target_title = target_title.clone();
    let on_keydown = move |evt: KeyboardEvent| {
        // Enter submits, Shift+Enter inserts a newline — matches the
        // message_input convention so muscle memory carries.
        if evt.key() != Key::Enter || evt.modifiers().shift() {
            return;
        }
        evt.prevent_default();
        let q = question.read().trim().to_string();
        if q.is_empty() || submitting() {
            return;
        }
        let options: Vec<String> = options_raw
            .read()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        submitting.set(true);
        let target_for_async = submit_kbd_target_id.clone();
        let title_for_toast = submit_kbd_target_title.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = api::ask_agent(&target_for_async, &q, &options).await;
            submitting.set(false);
            match result {
                Ok(_) => {
                    toasts
                        .write()
                        .push(ToastKind::Info, format!("Asked {title_for_toast}…"));
                    // Clear the draft so reopening the composer for the same
                    // agent gives a fresh form. Without this, the previously-
                    // submitted question reappears (stale-hook tracker matches
                    // the unchanged target id and skips the reset path).
                    question.set(String::new());
                    options_raw.set(String::new());
                    ui.write().ask_composer_target = None;
                }
                Err(e) => {
                    errors::report_api_error(&mut toasts, "Ask agent", e);
                }
            }
        });
    };

    rsx! {
        ModalBackdrop {
            on_close: close_backdrop,
            div {
                class: "relative shadow-2xl w-[480px] max-w-[90vw] p-4",
                style: "background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }
                h3 {
                    class: "text-sm font-bold text-cream mb-2",
                    "Ask "
                    span { class: "text-sky", "{target_title}" }
                    " one-off"
                }
                p {
                    class: "text-xs text-gray-400 mb-3",
                    "Forks the agent for a single answer. The target's permanent history isn't touched."
                }
                textarea {
                    id: TEXTAREA_ID,
                    class: "w-full bg-gray-800 border border-gray-700 rounded p-2 text-sm text-gray-100 min-h-[100px] mb-2",
                    placeholder: "What do you want to ask? (Enter to send, Shift+Enter for newline)",
                    value: "{question}",
                    oninput: move |evt| question.set(evt.value()),
                    onkeydown: on_keydown,
                }
                input {
                    class: "w-full bg-gray-800 border border-gray-700 rounded p-2 text-xs text-gray-100 mb-3",
                    placeholder: "Optional options, comma-separated (no escapes — commas inside options aren't supported)",
                    value: "{options_raw}",
                    oninput: move |evt| options_raw.set(evt.value()),
                }
                div {
                    class: "flex items-center justify-end gap-2",
                    button {
                        class: "font-mono text-[11px] font-bold px-3 py-1.5 border border-gray-700 text-mute hover:text-cream rounded transition-colors",
                        style: "letter-spacing: 0.18em;",
                        onclick: close_btn,
                        "CANCEL"
                    }
                    button {
                        class: "font-mono text-[11px] font-bold px-3 py-1.5 bg-gold hover:bg-amber text-bg rounded transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                        style: "letter-spacing: 0.18em;",
                        disabled: question.read().trim().is_empty() || submitting(),
                        onclick: submit_click,
                        if submitting() { "ASKING…" } else { "ASK" }
                    }
                }
            }
        }
    }
}
