//! Bottom-left read-only readout: zoom, world-space viewport center, fit key.

use dioxus::prelude::*;

use crate::components::canvas::canvas_size;
use crate::models::{CameraState, UiState};

#[component]
pub fn CameraHud() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let camera = use_context::<Signal<CameraState>>();
    if !ui.read().show_xyzoom {
        return rsx! {};
    }
    let cam = camera.read().camera.clone();
    let (canvas_w, canvas_h) = canvas_size();
    let (center_wx, center_wy) = cam.screen_to_world(canvas_w / 2.0, canvas_h / 2.0);

    rsx! {
        div {
            // Hidden below md so it never overlaps the minimap.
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
