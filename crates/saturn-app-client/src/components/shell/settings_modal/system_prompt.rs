use dioxus::prelude::*;

#[cfg(test)]
mod tests;

use crate::components::shell::LabeledTextarea;
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::{call_if_mounted, use_mounted};
use crate::models::ToastState;
#[cfg(not(test))]
use crate::net::api;
#[cfg(test)]
use tests::request_api as api;

#[component]
pub fn SystemPromptSection(on_close: EventHandler) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    // Settings can close mid-request: .set() on a dropped signal panics.
    let mut prompt_text = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut loaded = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mounted = use_mounted();

    use_future(move || async move {
        match api::fetch_system_prompt().await {
            Ok(value) => {
                prompt_text.set(value.unwrap_or_default());
                loaded.set(true);
            }
            Err(e) => error_msg.set(Some(e)),
        }
    });

    let on_input = use_callback(move |value| {
        if loaded() && !saving() {
            prompt_text.set(value);
        }
    });
    let save_handler = use_callback(move |()| {
        if !loaded() || saving() {
            return;
        }
        let text = prompt_text.read().clone();
        saving.set(true);
        error_msg.set(None);
        let mounted = mounted.clone();
        dioxus::core::spawn_forever(async move {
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
    });
    #[cfg(test)]
    tests::capture(on_input, save_handler);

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
            fieldset {
                disabled: !loaded() || saving(),
                LabeledTextarea {
                    label: "".to_string(),
                    placeholder: "Enter system prompt addendum...".to_string(),
                    value: prompt_text.read().clone(),
                    rows: 6u32,
                    on_input,
                }
            }
            if !loaded() {
                p {
                    class: "text-xs text-gray-500",
                    if error_msg.read().is_some() {
                        "Instructions could not load. Close and reopen settings to retry before editing."
                    } else {
                        "Loading instructions..."
                    }
                }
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
                    class: if !loaded() || saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: !loaded() || saving(),
                    onclick: move |_| save_handler.call(()),
                    "{save_text}"
                }
            }
        }
    }
}
