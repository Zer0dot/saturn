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

    // Window-level Esc listener, registered while the lightbox is open. RAII
    // handle persists across renders via `use_hook` and is cleared when the
    // url goes back to None.
    //
    // The signal read MUST happen inside the effect closure — that's what
    // subscribes the effect to `lightbox` changes. Reading outside subscribes
    // the component but Dioxus 0.7's effect won't re-run unless its closure
    // body reads a signal.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_effect = listeners.clone();
    use_effect(move || {
        let is_open = lightbox.read().url.is_some();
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

    let Some(url) = lightbox.read().url.clone() else {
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
