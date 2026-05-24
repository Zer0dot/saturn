//! Smooth camera tweening via `requestAnimationFrame`.
//!
//! `animate_camera_to(ui, target, duration_ms)` lerps `UiState.camera` from
//! its current value to `target` over `duration_ms`, easing with
//! `ease_in_out_cubic`. Cancellation is generation-based: each call mints a
//! fresh `anim_id`, writes it to `UiState.camera_anim_id`, and bails on each
//! tick if the field has been changed by anyone else (a later animation, a
//! pan, a zoom). Direct camera writers MUST clear `camera_anim_id` to `None`
//! so they don't fight an in-flight animation frame-by-frame.
//!
//! Caller: `components/files_panel.rs::on_jump` for the Jump-to-message pan.
//! The cancel hooks in `canvas.rs`, `main.rs`, and `agent_launcher.rs` clear
//! `camera_anim_id` on any direct camera write (user pan, fit-to-view, agent
//! launcher) so user gestures pre-empt the in-flight tween cleanly.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;

use crate::models::{Camera, UiState};

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

static NEXT_ANIM_ID: AtomicU64 = AtomicU64::new(1);

fn next_anim_id() -> u64 {
    NEXT_ANIM_ID.fetch_add(1, Ordering::Relaxed)
}

fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t.powi(3)
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

fn lerp(from: &Camera, to: &Camera, t: f64) -> Camera {
    Camera {
        x: from.x + (to.x - from.x) * t,
        y: from.y + (to.y - from.y) * t,
        zoom: from.zoom + (to.zoom - from.zoom) * t,
    }
}

fn now_ms() -> f64 {
    // `Date::now()` is millisecond-resolution and not strictly monotonic, but
    // for sub-second animations the difference vs. `performance.now()` is
    // imperceptible and we avoid pulling in the `Performance` web-sys feature.
    js_sys::Date::now()
}

fn schedule_next(cb: &RafCallback) {
    if let Some(window) = web_sys::window() {
        if let Some(closure) = cb.borrow().as_ref() {
            let _ = window.request_animation_frame(closure.as_ref().unchecked_ref());
        }
    }
}

/// Tween `UiState.camera` to `target` over `duration_ms` using rAF + cubic
/// ease-in-out. Cancels any prior in-flight animation. Pass `duration_ms <= 0`
/// for an immediate snap.
pub fn animate_camera_to(mut ui: Signal<UiState>, target: Camera, duration_ms: f64) {
    if duration_ms <= 0.0 {
        let mut ui_w = ui.write();
        ui_w.camera = target;
        // Programmatic camera move — keep the parallax tracker in lock-step
        // so the backdrop ends up at the right offset for the new view.
        ui_w.parallax_pan = (ui_w.camera.x, ui_w.camera.y);
        ui_w.camera_anim_id = None;
        return;
    }

    let anim_id = next_anim_id();
    let start = now_ms();
    let from = {
        let mut ui_w = ui.write();
        ui_w.camera_anim_id = Some(anim_id);
        ui_w.camera.clone()
    };

    // Self-referential closure: the closure captures `cb_inner` (a clone of
    // `cb`), which holds the closure itself. The cycle keeps the Closure alive
    // across rAF ticks; we break it on terminate by `take()`-ing the cell.
    let cb: RafCallback = Rc::new(RefCell::new(None));
    let cb_inner = cb.clone();

    *cb.borrow_mut() = Some(Closure::new(move |_ts: f64| {
        // Use `performance.now()` directly rather than the rAF arg so the time
        // base matches `start` (the rAF arg is also DOMHighResTimeStamp on
        // modern browsers, but reading the same source twice is robust).
        let elapsed = now_ms() - start;
        let t = (elapsed / duration_ms).clamp(0.0, 1.0);
        let eased = ease_in_out_cubic(t);

        let mut ui_w = ui.write();
        if ui_w.camera_anim_id != Some(anim_id) {
            // Cancelled by a later animation or a direct camera write.
            drop(ui_w);
            let _ = cb_inner.borrow_mut().take();
            return;
        }
        ui_w.camera = lerp(&from, &target, eased);
        // Sync parallax tracker per frame so the backdrop rides the lerp
        // smoothly instead of snapping at end-of-animation.
        ui_w.parallax_pan = (ui_w.camera.x, ui_w.camera.y);

        if t >= 1.0 {
            ui_w.camera_anim_id = None;
            drop(ui_w);
            let _ = cb_inner.borrow_mut().take();
            return;
        }
        drop(ui_w);
        schedule_next(&cb_inner);
    }));

    schedule_next(&cb);
    // Local `cb` Rc drops here. The only remaining strong ref is `cb_inner`
    // captured by the closure, plus the JS-side ref the browser holds while
    // the rAF is pending. Browser drops its ref after each callback fires;
    // we drop our self-ref by `take()`-ing the cell on the terminating tick.
}
