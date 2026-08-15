use dioxus::prelude::*;

use crate::components::shell::LabeledTextarea;
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::{call_if_mounted, use_mounted};
use crate::models::ToastState;
use crate::net::api;

#[component]
pub fn SystemPromptSection(on_close: EventHandler) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    // Settings can close mid-request: .set() on a dropped signal panics.
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mounted = use_mounted();

    use_effect(move || {
        if !loaded() {
            wasm_bindgen_futures::spawn_local(async move {
                match api::fetch_system_prompt().await {
                    Ok(Some(val)) => {
                        if let Ok(mut t) = prompt_text.try_write() {
                            *t = val;
                        }
                    }
                    Ok(None) => {
                        if let Ok(mut t) = prompt_text.try_write() {
                            t.clear();
                        }
                    }
                    Err(e) => {
                        if let Ok(mut em) = error_msg.try_write() {
                            *em = Some(e);
                        }
                    }
                }
                if let Ok(mut l) = loaded.try_write() {
                    *l = true;
                }
            });
        }
    });

    let save_handler = move |_| {
        let text = prompt_text.read().clone();
        saving.set(true);
        error_msg.set(None);
        let mounted = mounted.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_system_prompt(&text).await {
                Ok(()) => {
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                    call_if_mounted(&mounted, on_close, ());
                }
                Err(e) => {
                    match error_msg.try_write() {
                        Ok(mut em) => *em = Some(e),
                        // Form is gone — a failed save must not be silent.
                        Err(_) => report_api_error(&mut toasts, "Save system prompt", e),
                    }
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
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
