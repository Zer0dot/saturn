use dioxus::prelude::*;

use crate::models::{DustSpec, ParticleState, MSG_LIFETIME_MS};

/// Render all active particles + dissolution bursts.
///
/// **Message particles**: mounted by Dioxus on spawn with a stable DOM
/// `id="particle-{key}"`; `cx`/`cy` are live-updated each frame by
/// `sim_loop.rs` via direct `web_sys` writes (bypasses Dioxus), so the
/// dot stays on the edge line even as endpoints drag/jitter. CSS handles
/// only the opacity fade on the compositor.
///
/// **Dissolution bursts**: fully GPU-driven via CSS keyframes — the
/// anchor doesn't move (the ephemeral's last position is fixed), so
/// no per-frame updates needed.
///
/// Both render paths use `#[component]` instances so `key:` lives directly
/// on the for-loop child. Function-call-wrapped rsx (`{helper(item)}`)
/// places the key one level too deep — Dioxus falls back to positional
/// reconciliation and underlying DOM elements get reused across different
/// items, which restarts CSS animations on every `ParticleLayer` re-render.
#[component]
pub fn ParticleLayer() -> Element {
    let particles = use_context::<Signal<ParticleState>>();
    let particles_read = particles.read();

    rsx! {
        for p in particles_read.particles.iter() {
            MessageParticle {
                key: "msg-{p.key}",
                particle_key: p.key,
                from_x: p.from_x,
                from_y: p.from_y,
                color: p.color.clone(),
            }
        }

        for b in particles_read.bursts.iter() {
            DissolutionBurst {
                key: "burst-{b.key}",
                x: b.x,
                y: b.y,
                color: b.color.clone(),
                dust: b.dust.clone(),
            }
        }
    }
}

#[component]
fn MessageParticle(particle_key: u64, from_x: f64, from_y: f64, color: String) -> Element {
    // `id` lets `sim_loop.rs` find this circle by key for live cx/cy
    // updates each frame. CSS animation is opacity-only — position is
    // owned by the rAF, not the keyframe.
    let style = format!("animation: msg-particle {MSG_LIFETIME_MS}ms linear forwards;");
    rsx! {
        circle {
            id: "particle-{particle_key}",
            cx: "{from_x}",
            cy: "{from_y}",
            r: "4",
            fill: "{color}",
            style: "{style}",
            pointer_events: "none",
        }
    }
}

#[component]
fn DissolutionBurst(x: f64, y: f64, color: String, dust: Vec<DustSpec>) -> Element {
    rsx! {
        g {
            transform: "translate({x}, {y})",
            pointer_events: "none",
            for (i, d) in dust.iter().enumerate() {
                circle {
                    key: "{i}",
                    cx: "0",
                    cy: "0",
                    r: "2.2",
                    fill: "{color}",
                    style: "--dx: {d.dx}px; --dy: {d.dy}px; animation: burst-particle 700ms ease-out {d.delay_ms}ms forwards;",
                }
            }
        }
    }
}
