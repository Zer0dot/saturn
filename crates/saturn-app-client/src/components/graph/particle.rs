use dioxus::prelude::*;

use crate::models::{DustSpec, ParticleState, MSG_LIFETIME_MS};

/// Renders active message particles + dissolution bursts.
///
/// Particles: `sim_loop.rs` writes cx/cy per frame via raw DOM writes
/// (bypasses Dioxus; CSS only fades opacity). Bursts are pure CSS keyframes.
/// Both use `#[component]` children, not function-wrapped, to keep `key:`.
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
    // sim_loop.rs writes cx/cy via this id each frame; CSS only fades opacity.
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
