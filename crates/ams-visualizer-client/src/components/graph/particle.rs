use dioxus::prelude::*;

use crate::helpers::geometry::point_on_line;
use crate::models::{NodePositions, ParticleState};

/// Render all active particles.
#[component]
pub fn ParticleLayer() -> Element {
    let positions = use_context::<Signal<NodePositions>>();
    let particles = use_context::<Signal<ParticleState>>();

    let positions_read = positions.read();
    let particles_read = particles.read();

    rsx! {
        for particle in &particles_read.particles {
            {render_particle(&positions_read, particle)}
        }
    }
}

fn render_particle(
    positions: &NodePositions,
    particle: &crate::models::ActiveParticle,
) -> Element {
    let (fx, fy) = match positions.xy(&particle.from_id) {
        Some(p) => p,
        None => return rsx! {},
    };
    let (tx, ty) = match positions.xy(&particle.to_id) {
        Some(p) => p,
        None => return rsx! {},
    };
    let (x, y) = point_on_line(fx, fy, tx, ty, particle.progress);

    let color = &particle.color;
    let opacity = if particle.progress > 0.8 {
        1.0 - (particle.progress - 0.8) * 5.0
    } else {
        1.0
    };

    rsx! {
        circle {
            cx: "{x}",
            cy: "{y}",
            r: "4",
            fill: "{color}",
            opacity: "{opacity}",
        }
    }
}
