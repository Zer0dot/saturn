use dioxus::prelude::*;

use crate::net::api;

#[component]
pub fn MessageInput(agent_id: String) -> Element {
    let mut input_text = use_signal(String::new);
    let mut is_priority = use_signal(|| false);

    let aid_send = agent_id.clone();

    rsx! {
        div {
            class: "p-2 border-t border-gray-700",
            textarea {
                class: "w-full bg-gray-800 text-gray-200 text-xs p-2 rounded resize-none border border-gray-600 focus:border-blue-500 focus:outline-none",
                rows: "2",
                placeholder: "Send message...",
                value: "{input_text}",
                oninput: move |evt| input_text.set(evt.value()),
                onkeydown: move |evt| {
                    if evt.key() == Key::Enter && evt.modifiers().shift() {
                        evt.prevent_default();
                        let text = input_text.read().clone();
                        if !text.trim().is_empty() {
                            let id = aid_send.clone();
                            wasm_bindgen_futures::spawn_local(async move {
                                let _ = api::send_priority_message(&id, &text).await;
                            });
                            input_text.set(String::new());
                        }
                    } else if evt.key() == Key::Enter && !evt.modifiers().shift() {
                        evt.prevent_default();
                        let text = input_text.read().clone();
                        if !text.trim().is_empty() {
                            let id = aid_send.clone();
                            let priority = is_priority();
                            wasm_bindgen_futures::spawn_local(async move {
                                if priority {
                                    let _ = api::send_priority_message(&id, &text).await;
                                } else {
                                    let _ = api::send_message(&id, &text).await;
                                }
                            });
                            input_text.set(String::new());
                        }
                    }
                },
            }
            div {
                class: "flex items-center justify-between mt-1",
                button {
                    class: "text-xs px-2 py-1 rounded transition-colors",
                    class: if is_priority() { "bg-orange-600 text-white" } else { "bg-gray-700 text-gray-400 hover:bg-gray-600" },
                    onclick: move |_| {
                        let current = is_priority();
                        is_priority.set(!current);
                    },
                    if is_priority() { "Priority ON" } else { "Priority" }
                }
                button {
                    class: "text-xs px-3 py-1 bg-blue-600 hover:bg-blue-500 text-white rounded",
                    onclick: move |_| {
                        let text = input_text.read().clone();
                        if !text.trim().is_empty() {
                            let id = agent_id.clone();
                            let priority = is_priority();
                            wasm_bindgen_futures::spawn_local(async move {
                                if priority {
                                    let _ = api::send_priority_message(&id, &text).await;
                                } else {
                                    let _ = api::send_message(&id, &text).await;
                                }
                            });
                            input_text.set(String::new());
                        }
                    },
                    "Send"
                }
            }
        }
    }
}
