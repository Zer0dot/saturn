use dioxus::prelude::*;

use crate::helpers::geometry::point_on_line;
use crate::models::{GraphState, ParticleState};

/// Render all active particles.
#[component]
pub fn ParticleLayer() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let particles = use_context::<Signal<ParticleState>>();

    let graph_read = graph.read();
    let particles_read = particles.read();

    rsx! {
        for particle in &particles_read.particles {
            {render_particle(&graph_read, particle)}
        }
    }
}

fn render_particle(
    graph: &crate::models::GraphState,
    particle: &crate::models::ActiveParticle,
) -> Element {
    let from_node = graph.nodes.get(&particle.from_id);
    let to_node = graph.nodes.get(&particle.to_id);

    let (x, y) = match (from_node, to_node) {
        (Some(f), Some(t)) => point_on_line(f.x, f.y, t.x, t.y, particle.progress),
        _ => return rsx! {},
    };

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
