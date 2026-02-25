use dioxus::prelude::*;

use crate::net::api;

#[component]
pub fn SettingsModal(on_close: EventHandler) -> Element {
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    // Fetch current value on mount
    use_effect(move || {
        if !loaded() {
            wasm_bindgen_futures::spawn_local(async move {
                match api::fetch_system_prompt().await {
                    Ok(Some(val)) => prompt_text.set(val),
                    Ok(None) => prompt_text.set(String::new()),
                    Err(e) => error_msg.set(Some(e)),
                }
                loaded.set(true);
            });
        }
    });

    let save_handler = move |_| {
        let text = prompt_text.read().clone();
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_system_prompt(&text).await {
                Ok(()) => {
                    saving.set(false);
                    on_close.call(());
                }
                Err(e) => {
                    error_msg.set(Some(e));
                    saving.set(false);
                }
            }
        });
    };

    let save_text = if saving() { "Saving..." } else { "Save" };

    rsx! {
        // Backdrop
        div {
            class: "fixed inset-0 bg-black/50 z-40 flex items-center justify-center",
            onclick: move |_| on_close.call(()),
            // Modal
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-2xl w-96 max-h-[80vh] flex flex-col",
                onclick: move |evt| evt.stop_propagation(),
                // Header
                div {
                    class: "flex items-center justify-between p-4 border-b border-gray-700",
                    h3 {
                        class: "text-sm font-bold text-white",
                        "System Prompt Addendum"
                    }
                    button {
                        class: "text-gray-400 hover:text-white text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                // Body
                div {
                    class: "p-4 flex flex-col gap-3",
                    p {
                        class: "text-xs text-gray-400",
                        "Text appended to every agent's system prompt. Read fresh each turn."
                    }
                    textarea {
                        class: "w-full h-40 bg-gray-800 border border-gray-600 rounded p-2 text-sm text-gray-200 resize-none focus:outline-none focus:border-blue-500",
                        placeholder: "Enter system prompt addendum...",
                        value: "{prompt_text}",
                        oninput: move |evt| prompt_text.set(evt.value()),
                    }
                    if let Some(ref err) = *error_msg.read() {
                        p {
                            class: "text-xs text-red-400",
                            "{err}"
                        }
                    }
                }
                // Footer
                div {
                    class: "flex justify-end gap-2 p-4 border-t border-gray-700",
                    button {
                        class: "text-xs px-3 py-1.5 bg-gray-700 hover:bg-gray-600 text-gray-300 rounded",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 bg-blue-600 hover:bg-blue-500 text-white rounded disabled:opacity-50",
                        disabled: saving(),
                        onclick: save_handler,
                        "{save_text}"
                    }
                }
            }
        }
    }
}
