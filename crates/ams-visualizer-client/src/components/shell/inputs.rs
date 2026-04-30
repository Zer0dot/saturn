use dioxus::prelude::*;

const INPUT_CLASS: &str = "w-full bg-gray-800 border border-gray-700 rounded px-2 py-1 text-xs text-gray-200 focus:outline-none focus:border-blue-500";

const LABEL_CLASS: &str = "block text-[10px] uppercase tracking-wide text-gray-400 mb-1";

#[component]
pub fn LabeledInput(
    label: String,
    placeholder: String,
    value: String,
    on_input: EventHandler<String>,
) -> Element {
    rsx! {
        div {
            if !label.is_empty() {
                label {
                    class: "{LABEL_CLASS}",
                    "{label}"
                }
            }
            input {
                r#type: "text",
                class: "{INPUT_CLASS}",
                placeholder: "{placeholder}",
                value: "{value}",
                oninput: move |evt| on_input.call(evt.value()),
            }
        }
    }
}

#[component]
pub fn LabeledTextarea(
    label: String,
    placeholder: String,
    value: String,
    on_input: EventHandler<String>,
    rows: Option<u32>,
) -> Element {
    let r = rows.unwrap_or(4);
    rsx! {
        div {
            if !label.is_empty() {
                label {
                    class: "{LABEL_CLASS}",
                    "{label}"
                }
            }
            textarea {
                class: "{INPUT_CLASS} resize-none",
                rows: "{r}",
                placeholder: "{placeholder}",
                value: "{value}",
                oninput: move |evt| on_input.call(evt.value()),
            }
        }
    }
}
