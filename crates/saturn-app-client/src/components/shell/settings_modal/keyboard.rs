use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener_with_capture, ListenerHandle};
use crate::models::{Action, KeyBinding, Keymap};

/// Rebind UI: click a row to capture the next key chord; Esc cancels.
#[component]
pub fn KeyboardSection() -> Element {
    let mut keymap = use_context::<Signal<Keymap>>();
    let mut capturing = use_signal(|| None::<Action>);
    let mut conflict = use_signal(|| None::<String>);

    // Capture-phase keydown consumes the event before bubble-phase listeners
    // (global shortcuts, ModalBackdrop's Esc-close); also sidesteps relying on
    // button focus (no-op on Safari). RAII-removed on capture end or unmount.
    let listener: Rc<RefCell<Option<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(None)));
    {
        let listener = listener.clone();
        use_effect(move || {
            let Some(action) = capturing() else {
                *listener.borrow_mut() = None;
                return;
            };
            let Some(window) = web_sys::window() else {
                return;
            };
            let target: web_sys::EventTarget = window.into();
            let handle = add_listener_with_capture(&target, "keydown", true, move |evt| {
                evt.stop_immediate_propagation();
                evt.prevent_default();
                let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() else {
                    return;
                };
                let key = kev.key();
                // Ignore lone modifier presses — keep waiting for the real key.
                if matches!(key.as_str(), "Shift" | "Control" | "Alt" | "Meta") {
                    return;
                }
                if key == "Escape" {
                    if let Ok(mut c) = capturing.try_write() {
                        *c = None;
                    }
                    return;
                }
                let kb = KeyBinding::new(
                    key,
                    kev.ctrl_key() || kev.meta_key(),
                    kev.shift_key(),
                    kev.alt_key(),
                );
                // Clone first — avoid holding keymap read guard across rebind/set.
                let Ok(mut m) = keymap.try_read().map(|k| k.clone()) else {
                    return;
                };
                match m.rebind(action, kb) {
                    Ok(()) => {
                        keymap.set(m);
                        if let Ok(mut c) = capturing.try_write() {
                            *c = None;
                        }
                        if let Ok(mut c) = conflict.try_write() {
                            *c = None;
                        }
                    }
                    Err(other) => {
                        if let Ok(mut c) = conflict.try_write() {
                            *c = Some(format!("Already bound to {}", other.label()));
                        }
                    }
                }
            });
            *listener.borrow_mut() = Some(handle);
        });
    }
    use_drop(move || {
        listener.borrow_mut().take();
    });

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Keyboard Shortcuts"
            }
            p {
                class: "text-xs text-gray-500",
                "Click a shortcut to rebind. Press the new key; Esc cancels."
            }
            for action in Action::ALL {
                div {
                    class: "flex items-center justify-between gap-3",
                    span { class: "text-xs text-cream", "{action.label()}" }
                    button {
                        class: "text-xs px-3 py-1.5 rounded border transition-colors min-w-[7rem] text-center",
                        class: if capturing() == Some(action) { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
                        onclick: move |_| {
                            capturing.set(Some(action));
                            conflict.set(None);
                        },
                        if capturing() == Some(action) {
                            "Press a key\u{2026}"
                        } else {
                            "{keymap.read().binding(action).display()}"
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
                    onclick: move |_| {
                        let mut m = keymap.read().clone();
                        m.reset();
                        keymap.set(m);
                        conflict.set(None);
                        capturing.set(None);
                    },
                    "Reset to defaults"
                }
            }
        }
    }
}
