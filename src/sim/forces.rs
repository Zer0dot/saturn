use crate::models::{AgentNode, Edge, EdgeKey, SimParams};
use std::collections::HashMap;

/// Node-node repulsion (inverse-square falloff).
pub fn apply_repulsion(nodes: &mut [&mut AgentNode], params: &SimParams) {
    let len = nodes.len();
    for i in 0..len {
        for j in (i + 1)..len {
            let dx = nodes[j].x - nodes[i].x;
            let dy = nodes[j].y - nodes[i].y;

            // Break symmetry for coincident nodes — deterministic nudge from indices
            let (dx, dy) = if dx.abs() < 0.01 && dy.abs() < 0.01 {
                let angle = (i.wrapping_mul(7).wrapping_add(j.wrapping_mul(13)) % 360) as f64
                    * std::f64::consts::PI / 180.0;
                (angle.cos() * 0.1, angle.sin() * 0.1)
            } else {
                (dx, dy)
            };

            let dist_sq = dx * dx + dy * dy;
            let min_dist_sq = 100.0; // prevent division by tiny values
            let dist_sq = dist_sq.max(min_dist_sq);
            let force = params.repulsion_strength / dist_sq;
            let dist = dist_sq.sqrt();
            let fx = force * dx / dist;
            let fy = force * dy / dist;

            if !nodes[i].pinned {
                nodes[i].vx -= fx / nodes[i].mass;
                nodes[i].vy -= fy / nodes[i].mass;
            }
            if !nodes[j].pinned {
                nodes[j].vx += fx / nodes[j].mass;
                nodes[j].vy += fy / nodes[j].mass;
            }
        }
    }
}

/// Link spring force — connected nodes attract toward rest distance.
pub fn apply_springs(
    nodes_map: &mut HashMap<String, AgentNode>,
    edges: &HashMap<EdgeKey, Edge>,
    params: &SimParams,
) {
    for edge in edges.values() {
        let (x1, y1, m1, p1, x2, y2, m2, p2) = {
            let from = match nodes_map.get(&edge.from) {
                Some(n) => n,
                None => continue,
            };
            let to = match nodes_map.get(&edge.to) {
                Some(n) => n,
                None => continue,
            };
            (from.x, from.y, from.mass, from.pinned, to.x, to.y, to.mass, to.pinned)
        };

        let dx = x2 - x1;
        let dy = y2 - y1;
        let dist = (dx * dx + dy * dy).sqrt().max(1.0);
        let displacement = dist - params.spring_rest_length;
        let force = params.spring_stiffness * displacement;
        let fx = force * dx / dist;
        let fy = force * dy / dist;

        if !p1 {
            if let Some(from) = nodes_map.get_mut(&edge.from) {
                from.vx += fx / m1;
                from.vy += fy / m1;
            }
        }
        if !p2 {
            if let Some(to) = nodes_map.get_mut(&edge.to) {
                to.vx -= fx / m2;
                to.vy -= fy / m2;
            }
        }
    }
}

/// Workstream clustering — same-workstream agents attract each other.
pub fn apply_workstream_clustering(nodes: &mut [&mut AgentNode], params: &SimParams) {
    let len = nodes.len();
    for i in 0..len {
        for j in (i + 1)..len {
            let same_ws = matches!((&nodes[i].workstream, &nodes[j].workstream), (Some(a), Some(b)) if a == b);
            if !same_ws {
                continue;
            }

            let dx = nodes[j].x - nodes[i].x;
            let dy = nodes[j].y - nodes[i].y;
            let dist = (dx * dx + dy * dy).sqrt().max(1.0);
            let fx = params.workstream_attraction * dx / dist;
            let fy = params.workstream_attraction * dy / dist;

            if !nodes[i].pinned {
                nodes[i].vx += fx;
                nodes[i].vy += fy;
            }
            if !nodes[j].pinned {
                nodes[j].vx -= fx;
                nodes[j].vy -= fy;
            }
        }
    }
}


