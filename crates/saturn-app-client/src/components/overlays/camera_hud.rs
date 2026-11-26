//! Bottom-left camera readout — zoom factor, world-space viewport center, fit
//! hint. Read-only glass strip. Mono-caps, mute on glass with cream values.

use dioxus::prelude::*;

use crate::models::{CameraState, UiState};

#[component]
pub fn CameraHud() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let camera = use_context::<Signal<CameraState>>();
    // Hidden unless the user opts in from Settings.
    if !ui.read().show_xyzoom {
        return rsx! {};
    }
    let cam = camera.read().camera.clone();

    // Viewport-center world coords, not top-left; 1000×700 is pre-paint fallback.
    let (canvas_w, canvas_h) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.width(), rect.height())
        })
        .unwrap_or((1000.0, 700.0));
    let center_wx = (canvas_w / 2.0 - cam.x) / cam.zoom;
    let center_wy = (canvas_h / 2.0 - cam.y) / cam.zoom;

    rsx! {
        div {
            // pointer-events:none — read-only, doesn't block canvas panning.
            // hidden md:flex — hides below ~768px to avoid the Thumbnail overlap.
            class: "absolute pointer-events-none hidden md:flex items-center gap-3 px-3 py-1.5",
            style: "bottom: 16px; left: 16px; height: 24px; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid var(--border); border-radius: 2px; \
                    font-family: 'JetBrains Mono', monospace; font-size: 10px; \
                    letter-spacing: 0.12em;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            HudPair { label: "ZOOM", value: format!("{:.2}×", cam.zoom) }
            span { class: "text-mute opacity-40", "·" }
            HudPair { label: "X", value: format!("{:.0}", center_wx) }
            HudPair { label: "Y", value: format!("{:.0}", center_wy) }
            span { class: "text-mute opacity-40", "·" }
            span { class: "text-mute", "FIT" }
            span {
                class: "text-cream",
                style: "background-color: rgba(255,255,255,0.04); border: 1px solid var(--border); padding: 0 5px; border-radius: 2px;",
                "F"
            }
        }
    }
}

#[component]
fn HudPair(label: &'static str, value: String) -> Element {
    rsx! {
        span {
            class: "flex items-center gap-1.5",
            span { class: "text-mute", "{label}" }
            span { class: "text-cream", "{value}" }
        }
    }
}
