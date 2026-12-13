use crate::models::Action;
use dioxus::prelude::*;
use saturn_app_client::ui::ActionButton;

#[component]
pub(super) fn Keyboard() -> Element {
    let editor = crate::bindings::use_editor();
    let capturing = editor.capturing;
    let conflict = editor.conflict;
    let actions = editor
        .actions()
        .into_iter()
        .filter(|action| !matches!(action, Action::ToggleDevPanel | Action::FitToViewport));
    rsx! {
        section { class: "settings-section", id: "settings-bindings",
            h3 { "Shortcut bindings" }
            p { class: "ui-secondary", "Select a shortcut, then press a key chord. Escape cancels capture. Canvas-only shortcuts remain in legacy Settings." }
            for action in actions {
                div { class: "ui-setting-row",
                    span { "{action.label()}" }
                    button { class: "ui-button", r#type: "button", aria_pressed: (capturing() == Some(action)).to_string(),
                        onclick: move |_| editor.capture(action),
                        if capturing() == Some(action) { "Press a key…" } else { "{editor.display(action)}" }
                    }
                }
            }
            if let Some(error) = conflict() { p { class: "ui-error", role: "alert", "{error}" } }
            ActionButton { label: "Reset all shortcuts to defaults", onclick: move |_| {
                editor.reset();
            } }
        }
    }
}
