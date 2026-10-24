use std::{cell::RefCell, rc::Rc};

use dioxus::prelude::*;
use saturn_app_client::ui::ActionButton;
use wasm_bindgen::JsCast;

use crate::{
    helpers::dom::{add_listener_with_capture, ListenerHandle},
    models::{Action, KeyBinding, Keymap},
};

#[component]
pub(super) fn Keyboard() -> Element {
    let mut keymap = use_context::<Signal<Keymap>>();
    let mut capturing = use_signal(|| None::<Action>);
    let mut conflict = use_signal(|| None::<String>);
    let listener: Rc<RefCell<Option<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(None)));
    {
        let listener = listener.clone();
        use_effect(move || {
            let Some(action) = capturing() else {
                listener.borrow_mut().take();
                return;
            };
            let Some(window) = web_sys::window() else {
                return;
            };
            let target: web_sys::EventTarget = window.into();
            *listener.borrow_mut() = Some(add_listener_with_capture(
                &target,
                "keydown",
                true,
                move |event| {
                    event.stop_immediate_propagation();
                    event.prevent_default();
                    let Ok(event) = event.dyn_into::<web_sys::KeyboardEvent>() else {
                        return;
                    };
                    let key = event.key();
                    if matches!(key.as_str(), "Shift" | "Control" | "Alt" | "Meta") {
                        return;
                    }
                    if key == "Escape" {
                        capturing.set(None);
                        return;
                    }
                    let binding = KeyBinding::new(
                        key,
                        event.ctrl_key() || event.meta_key(),
                        event.shift_key(),
                        event.alt_key(),
                    );
                    let mut next = keymap.peek().clone();
                    match next.rebind(action, binding) {
                        Ok(()) => {
                            keymap.set(next);
                            capturing.set(None);
                            conflict.set(None);
                        }
                        Err(other) => {
                            conflict.set(Some(format!("Already bound to {}", other.label())))
                        }
                    }
                },
            ));
        });
    }
    use_drop(move || {
        listener.borrow_mut().take();
    });
    rsx! {
        section { class: "settings-section", id: "settings-bindings",
            h3 { "Shortcut bindings" }
            p { class: "ui-secondary", "Select a shortcut, then press a key chord. Escape cancels capture. Canvas-only shortcuts remain in legacy Settings." }
            for action in [Action::ToggleNodesSidebar, Action::ToggleAgentPanel, Action::ToggleAgentLauncher, Action::CreateAgent, Action::EscapeOrSettings] {
                div { class: "ui-setting-row",
                    span { "{action.label()}" }
                    button { class: "ui-button", r#type: "button", aria_pressed: (capturing() == Some(action)).to_string(),
                        onclick: move |_| { capturing.set(Some(action)); conflict.set(None); },
                        if capturing() == Some(action) { "Press a key…" } else { "{keymap.read().binding(action).display()}" }
                    }
                }
            }
            if let Some(error) = conflict() { p { class: "ui-error", role: "alert", "{error}" } }
            ActionButton { label: "Reset all shortcuts to defaults", onclick: move |_| {
                let mut next = keymap.peek().clone(); next.reset(); keymap.set(next); capturing.set(None); conflict.set(None);
            } }
        }
    }
}
