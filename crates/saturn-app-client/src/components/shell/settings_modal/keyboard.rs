use super::SettingsSection;
use dioxus::prelude::*;

#[component]
pub fn KeyboardSection() -> Element {
    let editor = crate::bindings::use_editor();
    let capturing = editor.capturing;
    let conflict = editor.conflict;
    rsx! {
        SettingsSection {
            title: "Keyboard Shortcuts", description: "Click a shortcut to rebind. Press the new key; Esc cancels.",
            for action in editor.actions() {
                div {
                    class: "flex items-center justify-between gap-3",
                    span { class: "text-xs text-cream", "{action.label()}" }
                    button {
                        class: "text-xs px-3 py-1.5 rounded border transition-colors min-w-[7rem] text-center",
                        class: if capturing() == Some(action) { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
                        onclick: move |_| editor.capture(action),
                        if capturing() == Some(action) {
                            "Press a key\u{2026}"
                        } else {
                            "{editor.display(action)}"
                        }
                    }
                }
            }
            if let Some(msg) = conflict() {
                p { class: "text-xs text-rose-400", "{msg}" }
            }
            div {
                class: "flex justify-end",
                button {
                    class: "text-xs px-3 py-1.5 rounded border border-gray-700 text-mute hover:text-cream hover:border-gray-600 transition-colors",
                    onclick: move |_| editor.reset(),
                    "Reset to defaults"
                }
            }
        }
    }
}
