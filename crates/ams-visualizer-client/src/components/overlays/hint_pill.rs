//! Top-center pill with the basic pan/zoom/fit gestures. Dismissed
//! automatically after the user first pans, zooms, or fits — and remembered
//! across sessions via localStorage so returning users aren't re-greeted.

use dioxus::prelude::*;

use crate::helpers::storage;
use crate::models::UiState;

const STORAGE_KEY: &str = "ams_viz_hint_dismissed";

#[component]
pub fn HintPill() -> Element {
    let ui = use_context::<Signal<UiState>>();

    // `dismissed` carries both the user's prior choice (localStorage) and any
    // interaction during this session. Setting it writes through to storage so
    // the dismissal is sticky.
    let mut dismissed = use_signal(|| storage::get_json::<bool>(STORAGE_KEY).unwrap_or(false));

    // Capture the initial camera once on mount. Any subsequent camera mutation
    // (pan, zoom, fit) means the user has engaged with the canvas — dismiss
    // the hint. We seed from `ui.peek()` so the effect's initial run doesn't
    // self-trigger via the read it later does for reactivity.
    let initial_camera = use_hook(|| ui.peek().camera.clone());

    use_effect(move || {
        let cam = ui.read().camera.clone();
        if dismissed() {
            return;
        }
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
            // `max-width` keeps the pill inside the canvas on narrow viewports
            // (~<400px) — without it, the `translateX(-50%)` recenter clips
            // the left edge off-screen because the pill is wider than 50vw.
            // `white-space: nowrap` + the cap together degrade to an ellipsis
            // rather than wrapping into a multi-line tower.
            //
            // `role="status"` + `aria-live="polite"` makes the pill audible to
            // screen readers — without them the hint auto-dismisses before SR
            // users ever discover it. `polite` defers to in-progress speech
            // (vs `assertive`) since the hint is informational, not urgent.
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
