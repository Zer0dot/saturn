//! Smooth camera tweening via `requestAnimationFrame`.
//!
//! Cancellation is generation-based: each call mints a fresh `anim_id` into
//! `CameraState.camera_anim_id`; a tick bails if the id no longer matches. Direct
//! camera writers MUST clear `camera_anim_id` to `None` or they'll fight an
//! in-flight tween.

use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::prelude::*;

use crate::models::{Camera, CameraState};
use saturn_app_client::dom::run_frames;

static NEXT_ANIM_ID: AtomicU64 = AtomicU64::new(1);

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

/// Not strictly monotonic, but fine for sub-second tweens.
fn now_ms() -> f64 {
    js_sys::Date::now()
}

/// Tween `CameraState.camera` to `target` over `duration_ms` using rAF + cubic
/// ease-in-out. Cancels any prior in-flight animation. Pass `duration_ms <= 0`
/// for an immediate snap.
pub fn animate_camera_to(mut cam: Signal<CameraState>, target: Camera, duration_ms: f64) {
    if duration_ms <= 0.0 {
        cam.write().jump_to(target);
        return;
    }

    let anim_id = NEXT_ANIM_ID.fetch_add(1, Ordering::Relaxed);
    let start = now_ms();
    let from = {
        let mut cam_w = cam.write();
        cam_w.camera_anim_id = Some(anim_id);
        cam_w.camera.clone()
    };

    run_frames(move || {
        let t = ((now_ms() - start) / duration_ms).clamp(0.0, 1.0);
        let mut cam_w = cam.write();
        // A later animation or a direct camera write cancels this one.
        let live = cam_w.camera_anim_id == Some(anim_id);
        if live {
            cam_w.camera = lerp(&from, &target, ease_in_out_cubic(t));
            // Sync parallax per frame so backdrop rides the lerp, not snaps at the end.
            cam_w.parallax_pan = (cam_w.camera.x, cam_w.camera.y);
            if t >= 1.0 {
                cam_w.camera_anim_id = None;
            }
        }
        live && t < 1.0
    });
}
