//! Viewport-anchored backdrop, back to front: gradients, starfield, ring band.
//! Parallax follows `CameraState.parallax_pan`, which tracks pan/fit/jump but
//! not zoom, so the backdrop holds still while zooming.

use dioxus::prelude::*;

use crate::models::CameraState;

const STAR_COUNT: usize = 110;
/// Field wider than the viewport so pan drift never exposes empty edges.
const STAR_FIELD_MIN_X: f64 = -400.0;
const STAR_FIELD_MAX_X: f64 = 1900.0;
const STAR_FIELD_MIN_Y: f64 = -300.0;
const STAR_FIELD_MAX_Y: f64 = 1200.0;
const STAR_SEED: u64 = 0x5A7_07ED_1973_0411; // fixed seed, deterministic layout

/// Fraction of the pan each layer follows; smaller reads as more distant.
const STAR_PARALLAX: f64 = 0.0075;
const RING_PARALLAX: f64 = 0.0375;

/// Ring centre offset past the upper-left viewport corner.
const RING_OFFSET_X: f64 = 80.0;
const RING_OFFSET_Y: f64 = 60.0;

#[component]
pub fn BackdropDefs() -> Element {
    rsx! {
        defs {
            linearGradient {
                id: "saturn-bg-base",
                x1: "0", y1: "0", x2: "0", y2: "1",
                stop { offset: "0%",   stop_color: "#0a0d12" }
                stop { offset: "100%", stop_color: "#070a0f" }
            }
            radialGradient {
                id: "saturn-bg-sky",
                cx: "100%", cy: "0%", r: "70%",
                stop { offset: "0%",  stop_color: "rgba(122,146,176,0.05)" }
                stop { offset: "70%", stop_color: "rgba(122,146,176,0)" }
            }
            radialGradient {
                id: "saturn-bg-gold",
                cx: "50%", cy: "110%", r: "60%",
                stop { offset: "0%",  stop_color: "rgba(212,168,87,0.06)" }
                stop { offset: "60%", stop_color: "rgba(212,168,87,0)" }
            }
        }
    }
}

#[component]
pub fn ViewportBackdrop() -> Element {
    rsx! {
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-base)" }
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-sky)" }
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-gold)" }
    }
}

#[component]
pub fn ViewportStarfield() -> Element {
    let cam = use_context::<Signal<CameraState>>();
    let (px, py) = cam.read().parallax_pan;
    let tx = px * STAR_PARALLAX;
    let ty = py * STAR_PARALLAX;

    rsx! {
        g { transform: "translate({tx} {ty})", StarDots {} }
    }
}

/// Prop-less so camera writes re-render only the parent's transform.
#[component]
fn StarDots() -> Element {
    let stars = use_hook(generate_stars);
    rsx! {
        for (idx, (x, y, r, opacity)) in stars.iter().enumerate() {
            circle {
                key: "{idx}",
                cx: "{x}",
                cy: "{y}",
                r: "{r}",
                fill: "#ede4c8",
                opacity: "{opacity}",
            }
        }
    }
}

#[component]
pub fn ViewportRingBand() -> Element {
    let cam = use_context::<Signal<CameraState>>();
    let (px, py) = cam.read().parallax_pan;

    let cx = -RING_OFFSET_X + px * RING_PARALLAX;
    let cy = -RING_OFFSET_Y + py * RING_PARALLAX;

    rsx! {
        g {
            transform: "translate({cx} {cy}) rotate(-22)",
            ellipse { cx: "0", cy: "0", rx: "1450", ry: "540",
                fill: "none", stroke: "rgba(212,168,87,0.14)", stroke_width: "1.4",
            }
            ellipse { cx: "0", cy: "0", rx: "1800", ry: "680",
                fill: "none", stroke: "rgba(212,168,87,0.10)", stroke_width: "1.2",
            }
            ellipse { cx: "0", cy: "0", rx: "2150", ry: "820",
                fill: "none", stroke: "rgba(212,168,87,0.07)", stroke_width: "1.0",
            }
        }
    }
}

/// Deterministic LCG layout as `(x, y, r, opacity)`.
fn generate_stars() -> Vec<(f64, f64, f64, f64)> {
    let mut state: u64 = STAR_SEED;
    let mut next = || -> f64 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let span_x = STAR_FIELD_MAX_X - STAR_FIELD_MIN_X;
    let span_y = STAR_FIELD_MAX_Y - STAR_FIELD_MIN_Y;
    (0..STAR_COUNT)
        .map(|_| {
            let x = STAR_FIELD_MIN_X + next() * span_x;
            let y = STAR_FIELD_MIN_Y + next() * span_y;
            // Cubed so most stars are tiny.
            let r = 0.4 + next().powi(3) * 1.6;
            let opacity = 0.2 + next() * 0.5;
            (x, y, r, opacity)
        })
        .collect()
}
