use crate::models::{AgentNode, AgentStatus, Edge, EdgeKey, Position, SimParams, SimState};
use std::collections::HashMap;

/// Pixels from parent center to each fork's orbit ring. Sized in lockstep
/// with NODE_RADIUS (currently 10.5) + ring band so forks read as proximate
/// probes rather than distant strangers.
pub const ORBIT_RADIUS: f64 = 45.0;

/// Radians added to `SimState.orbit_angle` per frame. At 60 FPS this works out
/// to a ~6s full revolution.
pub const ORBIT_ANGULAR_VEL_PER_TICK: f64 = std::f64::consts::TAU / (60.0 * 6.0);

/// Node-node repulsion (inverse-square falloff). Operates over agent ids only.
pub fn apply_repulsion(
    agent_ids: &[String],
    positions: &mut HashMap<String, Position>,
    params: &SimParams,
) {
    let len = agent_ids.len();
    for i in 0..len {
        for j in (i + 1)..len {
            let (p1_x, p1_y, p1_pinned, p1_mass) = match positions.get(&agent_ids[i]) {
                Some(p) => (p.x, p.y, p.pinned, p.mass),
                None => continue,
            };
            let (p2_x, p2_y, p2_pinned, p2_mass) = match positions.get(&agent_ids[j]) {
                Some(p) => (p.x, p.y, p.pinned, p.mass),
                None => continue,
            };

            let dx = p2_x - p1_x;
            let dy = p2_y - p1_y;

            // Break symmetry for coincident nodes — deterministic nudge from indices
            let (dx, dy) = if dx.abs() < 0.01 && dy.abs() < 0.01 {
                let angle = (i.wrapping_mul(7).wrapping_add(j.wrapping_mul(13)) % 360) as f64
                    * std::f64::consts::PI
                    / 180.0;
                (angle.cos() * 0.1, angle.sin() * 0.1)
            } else {
                (dx, dy)
            };

            let dist_sq = dx * dx + dy * dy;
            let min_dist_sq = 100.0;
            let dist_sq = dist_sq.max(min_dist_sq);
            let force = params.repulsion_strength / dist_sq;
            let dist = dist_sq.sqrt();
            let fx = force * dx / dist;
            let fy = force * dy / dist;

            if !p1_pinned {
                if let Some(p) = positions.get_mut(&agent_ids[i]) {
                    p.vx -= fx / p1_mass;
                    p.vy -= fy / p1_mass;
                }
            }
            if !p2_pinned {
                if let Some(p) = positions.get_mut(&agent_ids[j]) {
                    p.vx += fx / p2_mass;
                    p.vy += fy / p2_mass;
                }
            }
        }
    }
}

/// Link spring force — connected nodes attract toward rest distance.
pub fn apply_springs(
    edges: &HashMap<EdgeKey, Edge>,
    positions: &mut HashMap<String, Position>,
    params: &SimParams,
) {
    for edge in edges.values() {
        let (x1, y1, m1, p1) = match positions.get(&edge.from) {
            Some(p) => (p.x, p.y, p.mass, p.pinned),
            None => continue,
        };
        let (x2, y2, m2, p2) = match positions.get(&edge.to) {
            Some(p) => (p.x, p.y, p.mass, p.pinned),
            None => continue,
        };

        let dx = x2 - x1;
        let dy = y2 - y1;
        let dist = (dx * dx + dy * dy).sqrt().max(1.0);
        let displacement = dist - params.spring_rest_length;
        let force = params.spring_stiffness * displacement;
        let fx = force * dx / dist;
        let fy = force * dy / dist;

        if !p1 {
            if let Some(p) = positions.get_mut(&edge.from) {
                p.vx += fx / m1;
                p.vy += fy / m1;
            }
        }
        if !p2 {
            if let Some(p) = positions.get_mut(&edge.to) {
                p.vx -= fx / m2;
                p.vy -= fy / m2;
            }
        }
    }
}

/// Position each live ephemeral fork at a fixed-radius rotating offset from
/// its `ephemeral_parent_id` target. Siblings sharing a parent are evenly
/// spaced around the orbit ring (slot index = rank within sorted-by-id
/// siblings).
///
/// Skips terminated forks (their position is frozen at last orbit point so the
/// fade-out visual doesn't pop) and forks whose parent has no position
/// recorded yet (avoids the (0, 0) origin pile-up). Advances
/// `state.orbit_angle` once per call. Call this *every frame* regardless of
/// force-sim sleep state so the orbit motion stays smooth.
pub fn update_orbits(
    state: &mut SimState,
    nodes: &HashMap<String, AgentNode>,
    positions: &mut HashMap<String, Position>,
) {
    state.orbit_angle = (state.orbit_angle + ORBIT_ANGULAR_VEL_PER_TICK) % std::f64::consts::TAU;
    if state.ephemeral_ids.is_empty() {
        return;
    }

    // Group LIVE forks by parent so we can assign even slot offsets per orbit.
    // Terminated forks fall out of the orbit ring on this pass — their
    // position stays frozen at wherever they were last placed (visually they
    // get faded by the Terminated opacity treatment in node.rs).
    let mut groups: HashMap<&str, Vec<&str>> = HashMap::new();
    for fork_id in &state.ephemeral_ids {
        let Some(node) = nodes.get(fork_id) else {
            continue;
        };
        if matches!(node.status, AgentStatus::Terminated) {
            continue;
        }
        let Some(parent_id) = node.ephemeral_parent_id.as_deref() else {
            continue;
        };
        // Skip when the target has no recorded position. Falling back to
        // (0, 0) caused orphan-fork pile-up at the origin; leaving the fork's
        // last-known position alone is the lesser evil (fork stays put while
        // the target hydrates, then jumps into the ring on the next frame).
        if !positions.contains_key(parent_id) {
            continue;
        }
        groups.entry(parent_id).or_default().push(fork_id);
    }
    for siblings in groups.values_mut() {
        siblings.sort();
    }

    let tau = std::f64::consts::TAU;
    for (parent_id, siblings) in &groups {
        let Some(parent_pos) = positions.get(*parent_id) else {
            continue;
        };
        let (px, py) = (parent_pos.x, parent_pos.y);
        let n = siblings.len() as f64;
        for (slot, fork_id) in siblings.iter().enumerate() {
            let slot_offset = (slot as f64) * tau / n;
            let angle = state.orbit_angle + slot_offset;
            if let Some(p) = positions.get_mut(*fork_id) {
                p.x = px + ORBIT_RADIUS * angle.cos();
                p.y = py + ORBIT_RADIUS * angle.sin();
                p.vx = 0.0;
                p.vy = 0.0;
            }
        }
    }
}

/// Workstream clustering — same-workstream agents attract each other.
pub fn apply_workstream_clustering(
    agent_ids: &[String],
    nodes: &HashMap<String, AgentNode>,
    positions: &mut HashMap<String, Position>,
    params: &SimParams,
) {
    let len = agent_ids.len();
    for i in 0..len {
        for j in (i + 1)..len {
            let n_i = match nodes.get(&agent_ids[i]) {
                Some(n) => n,
                None => continue,
            };
            let n_j = match nodes.get(&agent_ids[j]) {
                Some(n) => n,
                None => continue,
            };
            let same_ws = matches!(
                (&n_i.workstream, &n_j.workstream),
                (Some(a), Some(b)) if a == b
            );
            if !same_ws {
                continue;
            }

            let (x1, y1, p1) = match positions.get(&agent_ids[i]) {
                Some(p) => (p.x, p.y, p.pinned),
                None => continue,
            };
            let (x2, y2, p2) = match positions.get(&agent_ids[j]) {
                Some(p) => (p.x, p.y, p.pinned),
                None => continue,
            };
            let dx = x2 - x1;
            let dy = y2 - y1;
            let dist = (dx * dx + dy * dy).sqrt().max(1.0);
            let fx = params.workstream_attraction * dx / dist;
            let fy = params.workstream_attraction * dy / dist;

            if !p1 {
                if let Some(p) = positions.get_mut(&agent_ids[i]) {
                    p.vx += fx;
                    p.vy += fy;
                }
            }
            if !p2 {
                if let Some(p) = positions.get_mut(&agent_ids[j]) {
                    p.vx -= fx;
                    p.vy -= fy;
                }
            }
        }
    }
}
