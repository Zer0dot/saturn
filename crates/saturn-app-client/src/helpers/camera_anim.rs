//! Smooth camera tweening via `requestAnimationFrame`.
//!
//! Cancellation is generation-based: each call mints a fresh `anim_id` into
//! `UiState.camera_anim_id`; a tick bails if the id no longer matches. Direct
//! camera writers MUST clear `camera_anim_id` to `None` or they'll fight an
//! in-flight tween.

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
    // Not strictly monotonic, but fine for sub-second tweens; avoids web-sys Performance.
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
        // Keep the parallax tracker in lock-step with the camera write.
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

    // cb_inner clones cb into the closure it holds; break the Rc cycle by
    // take()-ing the cell on terminate.
    let cb: RafCallback = Rc::new(RefCell::new(None));
    let cb_inner = cb.clone();

    *cb.borrow_mut() = Some(Closure::new(move |_ts: f64| {
        // Ignore rAF's ts arg; reuse now_ms() so the time base matches `start`.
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
        // Sync parallax per frame so backdrop rides the lerp, not snaps at the end.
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
    // Local cb Rc drops here; cb_inner + the pending rAF ref keep it alive
    // until take()-ing the cell on the terminating tick.
}
