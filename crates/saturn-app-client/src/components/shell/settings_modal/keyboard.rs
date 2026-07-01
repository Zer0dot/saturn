use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener_with_capture, ListenerHandle};
use crate::models::{Action, KeyBinding, Keymap, UiState};

/// Rebind UI for the window-level keyboard shortcuts. Clicking a row captures
/// the next key chord; Esc cancels capture without rebinding.
#[component]
pub fn KeyboardSection() -> Element {
    let mut keymap = use_context::<Signal<Keymap>>();
    let mut ui = use_context::<Signal<UiState>>();
    let show_hotkey_hints = ui.read().show_hotkey_hints;
    let show_xyzoom = ui.read().show_xyzoom;
    let show_minimap = ui.read().show_minimap;
    let mut capturing = use_signal(|| None::<Action>);
    let mut conflict = use_signal(|| None::<String>);

    // While a row is capturing, a capture-phase `window` keydown listener grabs
    // the next chord and consumes the event (stop_immediate_propagation +
    // prevent_default). Capture phase fires before any bubble-phase window
    // listener, so neither the global shortcut listener nor ModalBackdrop's
    // Esc-to-close acts on the key being bound. It also doesn't rely on the
    // clicked button keeping DOM focus (which Safari doesn't grant on click).
    // RAII-removed when capture ends (signal flips to None) or the panel unmounts.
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
                // Clone out before mutating so no keymap read guard is held
                // across the rebind/set.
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
            label {
                class: "flex items-center justify-between gap-3 cursor-pointer select-none",
                span { class: "text-xs text-cream", "Show hotkey hints" }
                input {
                    r#type: "checkbox",
                    checked: show_hotkey_hints,
                    onchange: move |evt| {
                        ui.write().show_hotkey_hints = evt.value() == "true";
                    },
                }
            }
            label {
                class: "flex items-center justify-between gap-3 cursor-pointer select-none",
                span { class: "text-xs text-cream", "Show coordinates & zoom" }
                input {
                    r#type: "checkbox",
                    checked: show_xyzoom,
                    onchange: move |evt| {
                        ui.write().show_xyzoom = evt.value() == "true";
                    },
                }
            }
            label {
                class: "flex items-center justify-between gap-3 cursor-pointer select-none",
                span { class: "text-xs text-cream", "Show minimap" }
                input {
                    r#type: "checkbox",
                    checked: show_minimap,
                    onchange: move |evt| {
                        ui.write().show_minimap = evt.value() == "true";
                    },
                }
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
