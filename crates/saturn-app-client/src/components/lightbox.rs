use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;
use crate::models::LightboxState;

/// Full-screen image viewer. Mounted at the App root; renders nothing when
/// `LightboxState.url` is `None`. Click on backdrop or Esc closes (Esc is
/// inherited from `ModalBackdrop`); click on the image itself does nothing
/// (so accidental clicks don't dismiss it).
#[component]
pub fn Lightbox() -> Element {
    let mut lightbox = use_context::<Signal<LightboxState>>();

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
