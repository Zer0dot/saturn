use dioxus::prelude::*;

use crate::components::shell::LabeledTextarea;
use crate::net::api;

#[component]
pub fn SystemPromptSection(on_close: EventHandler) -> Element {
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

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
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "System Prompt Addendum"
            }
            p {
                class: "text-xs text-gray-500",
                "Text appended to every agent's system prompt. Read fresh each turn."
            }
            LabeledTextarea {
                label: "".to_string(),
                placeholder: "Enter system prompt addendum...".to_string(),
                value: prompt_text.read().clone(),
                rows: 6u32,
                on_input: move |v| prompt_text.set(v),
            }
            if let Some(ref err) = *error_msg.read() {
                p {
                    class: "text-xs text-red-400",
                    "{err}"
                }
            }
            div {
                class: "flex justify-end",
                button {
                    class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving(),
                    onclick: save_handler,
                    "{save_text}"
                }
            }
        }
    }
}
