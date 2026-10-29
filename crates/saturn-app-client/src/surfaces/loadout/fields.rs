use super::Choice;
use dioxus::prelude::*;

#[component]
pub(super) fn TextField(
    id: String,
    label: String,
    value: String,
    disabled: bool,
    #[props(default)] multiline: bool,
    #[props(default = "text".into())] input_type: String,
    on_input: EventHandler<String>,
    #[props(default)] on_confirm: Option<EventHandler<()>>,
) -> Element {
    rsx! {
        div { class: "loadout-field",
            label { r#for: id.clone(), "{label}" }
            if multiline {
                textarea {
                    id: id.clone(), class: "ui-textarea", value, disabled,
                    oninput: move |e| on_input.call(e.value()),
                }
            } else {
                input {
                    id: id.clone(), class: "loadout-input", r#type: input_type, value, disabled,
                    oninput: move |e| on_input.call(e.value()),
                    onkeydown: move |event: KeyboardEvent| {
                        if !disabled && confirm_key(&event.key(), event.is_composing(), event.is_auto_repeating()) {
                            if let Some(confirm) = on_confirm {
                                event.prevent_default();
                                event.stop_propagation();
                                confirm.call(());
                            }
                        }
                    },
                }
            }
        }
    }
}

#[component]
pub(super) fn SelectField(
    id: String,
    label: String,
    value: String,
    options: Vec<Choice>,
    disabled: bool,
    onchange: EventHandler<String>,
) -> Element {
    rsx! {
        div { class: "loadout-field",
            label { r#for: id.clone(), "{label}" }
            select {
                id, class: "ui-select", value: value.clone(), disabled,
                onchange: move |e| onchange.call(e.value()),
                for option in options {
                    option { key: "{option.id}", value: option.id.clone(), selected: option.id == value, "{option.label}" }
                }
            }
        }
    }
}

pub(super) fn choices(values: &[(&str, &str)]) -> Vec<Choice> {
    values
        .iter()
        .map(|(id, label)| Choice {
            id: (*id).into(),
            label: (*label).into(),
        })
        .collect()
}

fn confirm_key(key: &Key, composing: bool, repeating: bool) -> bool {
    *key == Key::Enter && !composing && !repeating
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intentional_enter_ignores_composition_repeats_and_other_keys() {
        assert!(confirm_key(&Key::Enter, false, false));
        assert!(!confirm_key(&Key::Enter, true, false));
        assert!(!confirm_key(&Key::Enter, false, true));
        assert!(!confirm_key(&Key::Escape, false, false));
        assert!(!confirm_key(&Key::Character("a".into()), false, false));
    }
}
