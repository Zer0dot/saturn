use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::components::shell::ModalBackdrop;
use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::models::LightboxState;

/// Full-screen image viewer. Mounted at the App root; renders nothing when
/// `LightboxState.url` is `None`. Click on backdrop or Esc closes; click on
/// the image itself does nothing (so accidental clicks don't dismiss it).
#[component]
pub fn Lightbox() -> Element {
    let mut lightbox = use_context::<Signal<LightboxState>>();
    let url_opt = lightbox.read().url.clone();

    // Window-level Esc listener, registered while the lightbox is open. RAII
    // handle persists across renders via `use_hook` and is cleared when the
    // url goes back to None.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_effect = listeners.clone();
    let is_open = url_opt.is_some();
    use_effect(move || {
        if is_open {
            if let Some(window) = web_sys::window() {
                let target: web_sys::EventTarget = window.into();
                let handle = add_listener(&target, "keydown", move |evt| {
                    if let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() {
                        if kev.key() == "Escape" {
                            lightbox.write().url = None;
                        }
                    }
                });
                listeners_for_effect.borrow_mut().push(handle);
            }
        } else {
            listeners_for_effect.borrow_mut().clear();
        }
    });

    let Some(url) = url_opt else {
        return rsx! {};
    };

    rsx! {
        ModalBackdrop {
            on_close: move |_| {
                lightbox.write().url = None;
            },
            backdrop_class: "fixed inset-0 bg-black/80 z-[9999] flex items-center justify-center cursor-zoom-out".to_string(),
            img {
                src: "{url}",
                class: "max-w-[95vw] max-h-[95vh] object-contain rounded shadow-2xl",
            }
        }
    }
}
