pub mod forces;

use crate::models::{AgentNode, Edge, EdgeKey, SimParams};
use forces::*;
use std::collections::HashMap;

/// Run one tick of the force simulation.
/// Returns max node speed (used to decide when to sleep).
pub fn tick(
    nodes: &mut HashMap<String, AgentNode>,
    edges: &HashMap<EdgeKey, Edge>,
    params: &SimParams,
) -> f64 {
    // Collect mutable references for array-based forces
    let mut node_vec: Vec<&mut AgentNode> = nodes.values_mut().collect();

    // Apply forces that work on the node array
    apply_repulsion(&mut node_vec, params);
    apply_workstream_clustering(&mut node_vec, params);

    // Drop the vec so we can use the map for edge-based forces
    drop(node_vec);

    // Apply forces that need map lookups
    apply_springs(nodes, edges, params);
    apply_parent_child(nodes, params);

    // Integrate velocities + apply damping
    let mut max_speed = 0.0_f64;
    for node in nodes.values_mut() {
        if node.pinned {
            node.vx = 0.0;
            node.vy = 0.0;
            continue;
        }

        // Damping
        node.vx *= params.damping;
        node.vy *= params.damping;

        // Velocity cap
        let mut speed = (node.vx * node.vx + node.vy * node.vy).sqrt();
        if speed > params.max_velocity {
            let scale = params.max_velocity / speed;
            node.vx *= scale;
            node.vy *= scale;
            speed = params.max_velocity;
        }

        // Integrate position
        node.x += node.vx;
        node.y += node.vy;

        // Track max speed across all nodes
        max_speed = max_speed.max(speed);
    }

    max_speed
}
