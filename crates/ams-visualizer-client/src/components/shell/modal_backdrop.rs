use dioxus::prelude::*;

const DEFAULT_BACKDROP_CLASS: &str =
    "fixed inset-0 z-50 flex items-center justify-center bg-black/60";

/// Full-viewport backdrop that closes when its empty area is clicked. The
/// inner wrapper stops propagation so clicks on the modal panel itself don't
/// bubble back to the backdrop. The panel's own classes (rounded corners,
/// padding, max-width, etc.) belong to `children`, not here.
#[component]
pub fn ModalBackdrop(
    on_close: EventHandler<()>,
    children: Element,
    backdrop_class: Option<String>,
) -> Element {
    let class = backdrop_class.unwrap_or_else(|| DEFAULT_BACKDROP_CLASS.to_string());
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
