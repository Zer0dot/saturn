//! Top-center gesture hint, dismissed for good once the camera first moves.

use dioxus::prelude::*;

use crate::helpers::storage;
use crate::models::CameraState;

const STORAGE_KEY: &str = "saturn_hint_dismissed";

#[component]
pub fn HintPill() -> Element {
    let camera_state = use_context::<Signal<CameraState>>();

    let mut dismissed = use_signal(|| storage::get_json::<bool>(STORAGE_KEY).unwrap_or(false));

    let initial_camera = use_hook(|| camera_state.peek().camera.clone());

    // Checks `dismissed` first so the effect drops its camera subscription.
    use_effect(move || {
        if dismissed() {
            return;
        }
        let cam = camera_state.read().camera.clone();
        if (cam.x - initial_camera.x).abs() > 0.5
            || (cam.y - initial_camera.y).abs() > 0.5
            || (cam.zoom - initial_camera.zoom).abs() > 0.001
        {
            dismissed.set(true);
            storage::set_json(STORAGE_KEY, &true);
        }
    });

    if dismissed() {
        return rsx! {};
    }

    rsx! {
        div {
            class: "absolute pointer-events-none flex items-center gap-2 px-3 py-1.5 overflow-hidden",
            role: "status",
            aria_live: "polite",
            style: "top: 16px; left: 50%; transform: translateX(-50%); \
                    max-width: calc(100vw - 32px); white-space: nowrap; \
                    background-color: rgba(20,26,36,0.72); backdrop-filter: blur(8px); \
                    border: 1px solid var(--border); border-radius: 2px; \
                    font-family: 'JetBrains Mono', monospace; font-size: 10px; \
                    letter-spacing: 0.14em; color: var(--mute);",
            span { "DRAG" }
            span { class: "opacity-40", "·" }
            span { "SCROLL TO ZOOM" }
            span { class: "opacity-40", "·" }
            span { class: "text-cream", "F" }
            span { "TO FIT" }
        }
    }
}
