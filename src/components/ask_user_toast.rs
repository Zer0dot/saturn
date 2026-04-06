use dioxus::prelude::*;

use crate::helpers::markdown::render_markdown;
use crate::models::{AskUserState, UiState};

/// Global toast overlay for pending `ask_user` questions from agents.
/// Renders a stacked column of question cards in the top-right of the viewport.
#[component]
pub fn AskUserToast() -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let pending = ask_user.read().pending.clone();

    if pending.is_empty() {
        return rsx! {};
    }

    rsx! {
        div {
            class: "fixed top-16 right-4 flex flex-col gap-3 z-50",
            style: "width: 380px; max-width: calc(100vw - 2rem);",
            for question in pending.iter() {
                QuestionCard {
                    key: "{question.callback_id}",
                    agent_id: question.agent_id.clone(),
                    agent_title: question.agent_title.clone(),
                    callback_id: question.callback_id.clone(),
                    question: question.question.clone(),
                    options: question.options.clone(),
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
) -> Element {
    let mut ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = use_signal(|| false);

    // Focus the agent on the canvas when the header is clicked
    let aid_focus = agent_id.clone();
    let on_focus = move |_| {
        ui.write().selected_node = Some(aid_focus.clone());
    };

    // Send helper — moves answer text, spawns the API call, clears pending on success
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
                        // Optimistically remove this pending question.
                        // SSE callback.fulfilled would also remove it, idempotent.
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

    rsx! {
        div {
            class: "bg-gray-900/95 border border-purple-600/60 rounded-lg shadow-2xl backdrop-blur-sm p-3",

            // Header: agent title (clickable) + "asks" label
            div {
                class: "flex items-center gap-2 mb-2 pb-2 border-b border-gray-700/50",
                span { class: "text-purple-400 text-xs", "?" }
                span {
                    class: "text-purple-300 font-medium text-xs cursor-pointer hover:text-purple-200 transition-colors",
                    onclick: on_focus,
                    "{agent_title}"
                }
                span { class: "text-gray-500 text-[10px]", "asks" }
            }

            // Question body (markdown-rendered)
            div {
                class: "text-gray-200 text-xs mb-3 break-words",
                {render_markdown(&question)}
            }

            // Option buttons (if any)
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

            // Free-text reply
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
        }
    }
}
