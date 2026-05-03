use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::components::shell::{
    QUESTIONS_PANEL_ANCHOR_ID, QUESTIONS_PANEL_OUTSIDE_SELECTOR, QUESTIONS_PANEL_ROOT_ID,
};
use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::markdown::render_markdown;
use crate::models::{AskUserState, CurrentUserState, UiState, UsersState};

/// Dropdown panel anchored below the toolbar badge. Lists all pending
/// `ask_user` questions with reply UI (or read-only for targeted questions).
#[component]
pub fn QuestionsPanel() -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();

    // Window-level mousedown listener while open. Closes on outside click.
    //
    // We can't rely on `evt.stop_propagation()` inside the panel/badge to
    // shield this listener: Dioxus 0.7's `stop_propagation` only stops the
    // *synthetic* event from bubbling through the vdom — it does NOT call
    // `stopPropagation()` on the native browser event (see
    // dioxus-web/src/dom.rs, which only forwards `prevent_default`). So the
    // native mousedown reaches `window` regardless. Instead we check the
    // event target with `Element.closest()` — clicks inside the panel or
    // the toolbar badge are ignored; everything else closes.
    //
    // The signal read MUST happen inside the effect closure — that's what
    // subscribes the effect to `ui` changes. Reading outside subscribes the
    // component (so it re-renders) but Dioxus 0.7's effect won't re-run
    // unless its closure body reads a signal.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_effect = listeners.clone();
    use_effect(move || {
        let is_open = ui.read().questions_panel_open;
        if is_open {
            if let Some(window) = web_sys::window() {
                let target: web_sys::EventTarget = window.into();
                let mousedown_handle = add_listener(&target, "mousedown", move |evt| {
                    let Some(t) = evt.target() else { return };
                    let Ok(elem) = t.dyn_into::<web_sys::Element>() else { return };
                    if matches!(elem.closest(QUESTIONS_PANEL_OUTSIDE_SELECTOR), Ok(Some(_))) {
                        return;
                    }
                    ui.write().questions_panel_open = false;
                });
                // Esc closes regardless of focus — even if the user is
                // typing in the reply textarea inside the panel. Standard
                // popover UX. Mirrors `Lightbox` (`components/lightbox.rs`).
                let keydown_handle = add_listener(&target, "keydown", move |evt| {
                    let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() else { return };
                    if kev.key() == "Escape" {
                        ui.write().questions_panel_open = false;
                    }
                });
                let mut listeners = listeners_for_effect.borrow_mut();
                listeners.push(mousedown_handle);
                listeners.push(keydown_handle);
            }
            // Auto-focus the first reply textarea after mount. rAF
            // because the DOM hasn't been updated yet inside this effect
            // tick — querying for the panel right now would miss it.
            if let Some(window) = web_sys::window() {
                let cb = Closure::wrap(Box::new(move || {
                    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
                    let Some(panel) = doc.get_element_by_id(QUESTIONS_PANEL_ROOT_ID) else { return };
                    let Ok(Some(textarea)) = panel.query_selector("textarea") else { return };
                    let Ok(html) = textarea.dyn_into::<web_sys::HtmlElement>() else { return };
                    let _ = html.focus();
                }) as Box<dyn FnMut()>);
                let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
                cb.forget();
            }
        } else {
            listeners_for_effect.borrow_mut().clear();
            // Restore focus to the toolbar anchor on close, but only if
            // focus is still inside the panel (i.e. closed by Esc or by
            // pressing Send). If the user clicked elsewhere, their click
            // already moved focus — don't yank it back.
            if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                if let Some(active) = doc.active_element() {
                    if matches!(
                        active.closest(&format!("#{QUESTIONS_PANEL_ROOT_ID}")),
                        Ok(Some(_))
                    ) {
                        if let Some(anchor) = doc.get_element_by_id(QUESTIONS_PANEL_ANCHOR_ID) {
                            if let Ok(html) = anchor.dyn_into::<web_sys::HtmlElement>() {
                                let _ = html.focus();
                            }
                        }
                    }
                }
            }
        }
    });

    if !ui.read().questions_panel_open {
        return rsx! {};
    }

    let pending = ask_user.read().pending.clone();

    rsx! {
        div {
            id: QUESTIONS_PANEL_ROOT_ID,
            class: "fixed top-12 right-4 z-50 bg-gray-900/95 border border-purple-600/40 rounded-lg shadow-2xl backdrop-blur-sm",
            style: "width: 380px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 5rem);",

            // Header
            div {
                class: "flex items-center justify-between px-3 py-2 border-b border-gray-700/50",
                span {
                    class: "text-purple-300 text-xs font-medium",
                    "Pending Questions ({pending.len()})"
                }
            }

            // Scrollable body
            div {
                class: "overflow-y-auto p-2 flex flex-col gap-2",
                style: "max-height: calc(100vh - 8rem);",

                if pending.is_empty() {
                    div {
                        class: "text-gray-500 text-xs text-center py-6",
                        "No pending questions"
                    }
                }

                for question in pending.iter() {
                    QuestionCard {
                        key: "{question.callback_id}",
                        agent_id: question.agent_id.clone(),
                        agent_title: question.agent_title.clone(),
                        callback_id: question.callback_id.clone(),
                        question: question.question.clone(),
                        options: question.options.clone(),
                        target_user: question.target_user.clone(),
                    }
                }
            }
        }
    }
}

#[component]
fn QuestionCard(
    agent_id: String,
    agent_title: String,
    callback_id: String,
    question: String,
    options: Vec<String>,
    target_user: Option<String>,
) -> Element {
    let mut ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let users = use_context::<Signal<UsersState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = use_signal(|| false);

    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let can_answer = match &target_user {
        None => true,
        Some(tid) => my_id.as_deref() == Some(tid.as_str()),
    };

    let aid_focus = agent_id.clone();
    let on_focus = move |_| {
        ui.write().selected_node = Some(aid_focus.clone());
    };

    let send_answer = {
        let agent_id = agent_id.clone();
        let callback_id = callback_id.clone();
        move |answer: String| {
            if answer.trim().is_empty() || sending() {
                return;
            }
            sending.set(true);
            let a_id = agent_id.clone();
            let cb_id = callback_id.clone();
            wasm_bindgen_futures::spawn_local(async move {
                match crate::net::api::send_priority_message(&a_id, &answer, &[], Some(&cb_id)).await {
                    Ok(()) => {
                        ask_user.write().pending.retain(|q| q.callback_id != cb_id);
                    }
                    Err(e) => {
                        web_sys::console::warn_1(&format!("[ask_user reply] {e}").into());
                        sending.set(false);
                    }
                }
            });
        }
    };

    let send_free_text = {
        let mut send = send_answer.clone();
        move |_| {
            let text = reply_text.read().clone();
            send(text);
        }
    };

    let target_name = target_user.as_ref().and_then(|tid| {
        users.read().users.get(tid).map(|u| u.display_name.clone())
    });

    rsx! {
        div {
            class: "bg-gray-800/80 border border-gray-700/50 rounded-lg p-3",

            // Header
            div {
                class: "flex items-center gap-2 mb-2 pb-2 border-b border-gray-700/50",
                span { class: "text-purple-400 text-xs", "?" }
                span {
                    class: "text-purple-300 font-medium text-xs cursor-pointer hover:text-purple-200 transition-colors",
                    onclick: on_focus,
                    "{agent_title}"
                }
                span { class: "text-gray-500 text-[10px]", "asks" }
                if can_answer {
                    button {
                        class: "ml-auto text-gray-500 hover:text-gray-200 text-sm leading-none px-1 disabled:opacity-50 disabled:cursor-not-allowed",
                        title: "Dismiss (sends \"User declined to answer.\")",
                        disabled: sending(),
                        onclick: {
                            let mut send = send_answer.clone();
                            move |_| send("User declined to answer.".into())
                        },
                        "\u{00D7}"
                    }
                }
            }

            // Question body
            div {
                class: "text-gray-200 text-xs mb-3 break-words",
                {render_markdown(&question)}
            }

            if can_answer {
                if !options.is_empty() {
                    div {
                        class: "flex flex-col gap-1.5 mb-3",
                        for option in options.iter() {
                            {
                                let opt_text = option.clone();
                                let mut send = send_answer.clone();
                                rsx! {
                                    button {
                                        class: "text-left px-3 py-1.5 rounded bg-purple-900/30 hover:bg-purple-900/50 border border-purple-700/40 text-xs text-gray-200 transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                                        disabled: sending(),
                                        onclick: move |_| send(opt_text.clone()),
                                        "{option}"
                                    }
                                }
                            }
                        }
                    }
                }

                div {
                    class: "flex flex-col gap-1.5",
                    textarea {
                        class: "w-full px-2 py-1.5 rounded bg-gray-800 border border-gray-700 text-xs text-gray-200 placeholder:text-gray-500 resize-none focus:outline-none focus:border-purple-500",
                        rows: "2",
                        placeholder: "Type a reply…",
                        value: "{reply_text}",
                        disabled: sending(),
                        oninput: move |evt| reply_text.set(evt.value()),
                    }
                    button {
                        class: "self-end px-3 py-1 rounded bg-purple-600 hover:bg-purple-500 text-xs text-white font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                        disabled: sending() || reply_text.read().trim().is_empty(),
                        onclick: send_free_text,
                        if sending() { "Sending…" } else { "Send" }
                    }
                }
            } else {
                div {
                    class: "text-purple-400/70 text-[10px] italic",
                    if let Some(ref name) = target_name {
                        "{name} is being asked"
                    } else {
                        "Another user is being asked"
                    }
                }
            }
        }
    }
}
