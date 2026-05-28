//! Saturn chart-bg layers, from back to front:
//!   1. Page gradient composite (3 stacked viewport rects) — linear base +
//!      sky glow top-right + gold glow bottom-center.
//!   2. 22px radial dot grid — SVG `<pattern>` fill, viewport-anchored,
//!      reads as display chrome (does not pan with the camera).
//!   3. Starfield — ~110 deterministic cream dots, viewport-anchored, with
//!      a *very slow* pan parallax derived from camera state. Rendered
//!      behind the ring band so they read as the most distant layer.
//!   4. Ring band — 3 nested gold ellipses, centre off the upper-left
//!      corner so the bottom-right arcs cut diagonally across the viewport.
//!      Pan parallax slightly faster than the stars; no zoom response.
//!
//! All four layers mount as direct children of the SVG (viewport-anchored);
//! the camera transform `<g>` only contains the network itself.
//!
//! Parallax tracks `UiState.parallax_pan`, a separate tracker mirroring the
//! camera's pan deltas but **not updated by zoom events**. Pan and
//! programmatic camera moves (fit, jump, launcher) keep it in sync with
//! `camera.{x,y}`; scroll-wheel zoom intentionally doesn't touch it, so the
//! backdrop holds position during zoom. Snap-back via F resets parallax to
//! the fit-position camera coords → same offset as panning there organically.

use dioxus::prelude::*;

use crate::models::UiState;

const STAR_COUNT: usize = 110;
/// Star positions are pre-baked across this viewport-scale rectangle. Wider
/// than a typical chart area (~1500×900) to absorb pan-induced drift and
/// occasional wide viewports without showing empty edges.
const STAR_FIELD_MIN_X: f64 = -400.0;
const STAR_FIELD_MAX_X: f64 = 1900.0;
const STAR_FIELD_MIN_Y: f64 = -300.0;
const STAR_FIELD_MAX_Y: f64 = 1200.0;
const STAR_SEED: u64 = 0x5A7_07ED_1973_0411; // arbitrary; just freezes the layout
const DOT_GRID_TILE: i32 = 22;

/// Parallax factors — fractions of world-space camera position the layer
/// shifts by. Smaller = more distant (less perceived motion when panning).
/// Stars are 5× slower than the rings, putting them visually further back.
const STAR_PARALLAX: f64 = 0.0075;
const RING_PARALLAX: f64 = 0.0375;

/// Distance past the upper-left viewport corner where the ring centre sits
/// at the origin parallax offset. Negative both axes (i.e. centre at minus
/// these values) → centre is just off the corner, so a substantial chunk
/// of each ring's bottom-right quadrant is visible across the viewport.
const RING_OFFSET_X: f64 = 80.0;
const RING_OFFSET_Y: f64 = 60.0;

/// SVG `<defs>` block for backdrop assets — gradients + dot-grid pattern.
/// Mounts once near the top of the canvas SVG.
#[component]
pub fn BackdropDefs() -> Element {
    rsx! {
        defs {
            // Base vertical wash — slightly darker at the bottom edge so the
            // canvas feels lit from above (matches the off-axis Saturn glow).
            linearGradient {
                id: "saturn-bg-base",
                x1: "0", y1: "0", x2: "0", y2: "1",
                stop { offset: "0%",   stop_color: "#0a0d12" }
                stop { offset: "100%", stop_color: "#070a0f" }
            }
            // Sky glow — faint cool wash from the top-right corner.
            radialGradient {
                id: "saturn-bg-sky",
                cx: "100%", cy: "0%", r: "70%",
                stop { offset: "0%",  stop_color: "rgba(122,146,176,0.05)" }
                stop { offset: "70%", stop_color: "rgba(122,146,176,0)" }
            }
            // Gold glow — primary Saturn accent rising from the bottom edge.
            radialGradient {
                id: "saturn-bg-gold",
                cx: "50%", cy: "110%", r: "60%",
                stop { offset: "0%",  stop_color: "rgba(212,168,87,0.06)" }
                stop { offset: "60%", stop_color: "rgba(212,168,87,0)" }
            }
            // 22px radial-dot grid pattern. One cream-tinted dot per tile;
            // `patternUnits=userSpaceOnUse` so the spacing is exact pixels.
            pattern {
                id: "saturn-dot-grid",
                width: "{DOT_GRID_TILE}",
                height: "{DOT_GRID_TILE}",
                pattern_units: "userSpaceOnUse",
                circle {
                    cx: "{DOT_GRID_TILE / 2}",
                    cy: "{DOT_GRID_TILE / 2}",
                    r: "0.6",
                    fill: "rgba(232,223,200,0.08)",
                }
            }
        }
    }
}

/// Viewport-anchored gradient + dot-grid stack. Rendered first → behind
/// every other backdrop layer and behind the network.
#[component]
pub fn ViewportBackdrop() -> Element {
    rsx! {
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-base)" }
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-sky)" }
        rect { width: "100%", height: "100%", fill: "url(#saturn-bg-gold)" }
        rect { width: "100%", height: "100%", fill: "url(#saturn-dot-grid)" }
    }
}

/// Pre-baked starfield, viewport-anchored, with a slow deterministic pan
/// parallax. Stars are positioned in viewport-scale coords and the whole
/// group translates by `parallax_pan * STAR_PARALLAX` — same source as the
/// rings but a smaller factor, so they drift slower and read as deeper
/// background. No zoom response (parallax_pan is not touched by zoom).
#[component]
pub fn ViewportStarfield() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let (px, py) = ui.read().parallax_pan;
    let stars = use_hook(generate_stars);

    let tx = px * STAR_PARALLAX;
    let ty = py * STAR_PARALLAX;

    rsx! {
        g {
            transform: "translate({tx} {ty})",
            for star in stars.iter() {
                Star {
                    key: "{star.idx}",
                    x: star.x,
                    y: star.y,
                    r: star.r,
                    opacity: star.opacity,
                }
            }
        }
    }
}

/// Viewport-anchored ring band — three nested gold ellipses with centres
/// off the upper-left corner so the bottom-right arcs cut across the
/// viewport. Pan parallax slightly faster than the stars (rings appear
/// closer than the stars but still behind the network). No zoom response.
///
/// Parallax is `parallax_pan * RING_PARALLAX`; `parallax_pan` mirrors
/// `camera.{x,y}` for pans + programmatic moves but skips zoom events, so
/// the ring position only depends on where the camera is, not how the user
/// got there. F-key snap-back is exact.
#[component]
pub fn ViewportRingBand() -> Element {
    let ui = use_context::<Signal<UiState>>();
    let (px, py) = ui.read().parallax_pan;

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

#[derive(Clone)]
struct StarDot {
    idx: usize,
    x: f64,
    y: f64,
    r: f64,
    opacity: f64,
}

/// Linear-congruential generator. Constants from Numerical Recipes — a tiny
/// deterministic PRNG with adequate distribution for ~100 visual samples.
/// We don't need cryptographic quality; we need reproducibility.
fn generate_stars() -> Vec<StarDot> {
    let mut state: u64 = STAR_SEED;
    let mut next = || -> f64 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let span_x = STAR_FIELD_MAX_X - STAR_FIELD_MIN_X;
    let span_y = STAR_FIELD_MAX_Y - STAR_FIELD_MIN_Y;
    (0..STAR_COUNT)
        .map(|idx| {
            let x = STAR_FIELD_MIN_X + next() * span_x;
            let y = STAR_FIELD_MIN_Y + next() * span_y;
            // Radius weighted toward small (cube → most stars are tiny).
            let r = 0.4 + next().powi(3) * 1.6;
            // Opacity 0.2..=0.7, biased low.
            let opacity = 0.2 + next() * 0.5;
            StarDot {
                idx,
                x,
                y,
                r,
                opacity,
            }
        })
        .collect()
}

#[component]
fn Star(x: f64, y: f64, r: f64, opacity: f64) -> Element {
    rsx! {
        circle {
            cx: "{x}",
            cy: "{y}",
            r: "{r}",
            fill: "#ede4c8",
            opacity: "{opacity}",
        }
    }
}
