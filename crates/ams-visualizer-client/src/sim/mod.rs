pub mod forces;

use crate::models::{AgentNode, Edge, EdgeKey, Position, SimParams};
use forces::*;
use std::collections::HashMap;

/// Run one tick of the force simulation.
/// Returns max node speed (used to decide when to sleep).
///
/// Operates only on agents (ids from `nodes`). Effect positions stay static —
/// they're written by user drag + Welcome, not by sim.
pub fn tick(
    nodes: &HashMap<String, AgentNode>,
    edges: &HashMap<EdgeKey, Edge>,
    positions: &mut HashMap<String, Position>,
    params: &SimParams,
) -> f64 {
    let agent_ids: Vec<String> = nodes.keys().cloned().collect();

    apply_repulsion(&agent_ids, positions, params);
    apply_workstream_clustering(nodes, positions, params);
    apply_springs(edges, positions, params);

    // Integrate velocities + apply damping (agents only)
    let mut max_speed = 0.0_f64;
    for id in &agent_ids {
        let Some(p) = positions.get_mut(id) else { continue };
        if p.pinned {
            p.vx = 0.0;
            p.vy = 0.0;
            continue;
        }

        p.vx *= params.damping;
        p.vy *= params.damping;

        let mut speed = (p.vx * p.vx + p.vy * p.vy).sqrt();
        if speed > params.max_velocity {
            let scale = params.max_velocity / speed;
            p.vx *= scale;
            p.vy *= scale;
            speed = params.max_velocity;
        }

        p.x += p.vx;
        p.y += p.vy;

        max_speed = max_speed.max(speed);
    }

    max_speed
}
