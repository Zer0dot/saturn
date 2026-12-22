use crate::models::{AgentNode, AgentStatus, Edge, EdgeKey, Position, SimCache, SimParams};
use std::collections::HashMap;

/// Pixels from parent center to each fork's orbit ring.
pub const ORBIT_RADIUS: f64 = 45.0;

/// Radians added to `SimCache.orbit_angle` per frame (~6s revolution at 60 FPS).
pub const ORBIT_ANGULAR_VEL_PER_TICK: f64 = std::f64::consts::TAU / (60.0 * 6.0);

/// Dense per-agent snapshot, so the O(n²) pair passes never hash an id.
pub(super) struct Body<'a> {
    /// Index into `agent_ids`; seeds the coincident-node nudge.
    pub index: usize,
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub mass: f64,
    pub pinned: bool,
    pub workstream: Option<&'a str>,
}

/// Node-node repulsion (inverse-square falloff).
pub(super) fn apply_repulsion(bodies: &mut [Body], params: &SimParams) {
    for a in 0..bodies.len() {
        for b in (a + 1)..bodies.len() {
            let (p1, p2) = (&bodies[a], &bodies[b]);
            let (i, j, m1, m2) = (p1.index, p2.index, p1.mass, p2.mass);
            let dx = p2.x - p1.x;
            let dy = p2.y - p1.y;

            // Break symmetry for coincident nodes — deterministic nudge from indices
            let (dx, dy) = if dx.abs() < 0.01 && dy.abs() < 0.01 {
                let angle = (i.wrapping_mul(7).wrapping_add(j.wrapping_mul(13)) % 360) as f64
                    * std::f64::consts::PI
                    / 180.0;
                (angle.cos() * 0.1, angle.sin() * 0.1)
            } else {
                (dx, dy)
            };

            let dist_sq = (dx * dx + dy * dy).max(100.0);
            let force = params.repulsion_strength / dist_sq;
            let dist = dist_sq.sqrt();
            let fx = force * dx / dist;
            let fy = force * dy / dist;
            push(&mut bodies[a], -fx / m1, -fy / m1);
            push(&mut bodies[b], fx / m2, fy / m2);
        }
    }
}

/// Workstream clustering — same-workstream agents attract each other.
pub(super) fn apply_workstream_clustering(bodies: &mut [Body], params: &SimParams) {
    for a in 0..bodies.len() {
        for b in (a + 1)..bodies.len() {
            let (p1, p2) = (&bodies[a], &bodies[b]);
            if p1.workstream.is_none() || p1.workstream != p2.workstream {
                continue;
            }
            let dx = p2.x - p1.x;
            let dy = p2.y - p1.y;
            let dist = (dx * dx + dy * dy).sqrt().max(1.0);
            let fx = params.workstream_attraction * dx / dist;
            let fy = params.workstream_attraction * dy / dist;
            push(&mut bodies[a], fx, fy);
            push(&mut bodies[b], -fx, -fy);
        }
    }
}

fn push(body: &mut Body, dvx: f64, dvy: f64) {
    if !body.pinned {
        body.vx += dvx;
        body.vy += dvy;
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

/// Positions each live fork at a rotating offset from its parent, siblings spaced
/// evenly by id rank. Terminated forks freeze; parent-less skip. Call every frame.
pub fn update_orbits(
    state: &mut SimCache,
    nodes: &HashMap<String, AgentNode>,
    positions: &mut HashMap<String, Position>,
) {
    state.orbit_angle = (state.orbit_angle + ORBIT_ANGULAR_VEL_PER_TICK) % std::f64::consts::TAU;
    if state.ephemeral_ids.is_empty() {
        return;
    }

    // Group live forks by parent to assign even slot offsets per orbit.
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
        // No parent position yet: keep fork at last-known spot (avoids (0,0) pile-up).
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
