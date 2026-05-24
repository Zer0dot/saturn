use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};

const DEFAULT_BACKDROP_CLASS: &str =
    "fixed inset-0 z-50 flex items-center justify-center bg-black/60";

/// Full-viewport backdrop that closes when its empty area is clicked OR when
/// Esc is pressed. The inner wrapper stops propagation so clicks on the modal
/// panel itself don't bubble back to the backdrop. The panel's own classes
/// (rounded corners, padding, max-width, etc.) belong to `children`, not here.
#[component]
pub fn ModalBackdrop(
    on_close: EventHandler<()>,
    children: Element,
    backdrop_class: Option<String>,
) -> Element {
    let class = backdrop_class.unwrap_or_else(|| DEFAULT_BACKDROP_CLASS.to_string());

    // Esc-to-close: window keydown listener registered for the lifetime of
    // this component instance. RAII via ListenerHandle — cleared on unmount
    // through use_drop. This is the central place every modal that wraps
    // ModalBackdrop inherits Esc from.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_effect = listeners.clone();
    use_effect(move || {
        if let Some(window) = web_sys::window() {
            let target: web_sys::EventTarget = window.into();
            let handle = add_listener(&target, "keydown", move |evt| {
                if let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() {
                    if kev.key() == "Escape" {
                        on_close.call(());
                    }
                }
            });
            listeners_for_effect.borrow_mut().push(handle);
        }
    });
    use_drop(move || {
        listeners.borrow_mut().clear();
    });

    rsx! {
        div {
            class: "{class}",
            onclick: move |_| on_close.call(()),
            div {
                class: "contents",
                onclick: move |evt| evt.stop_propagation(),
                {children}
            }
        }
    }
}
