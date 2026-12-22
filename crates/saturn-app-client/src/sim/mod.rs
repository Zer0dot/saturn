pub mod forces;

use crate::models::{AgentNode, Edge, EdgeKey, Position, SimParams};
use forces::*;
use std::collections::HashMap;

/// Run one tick of the force simulation.
/// Returns max node speed (used to decide when to sleep).
pub fn tick(
    agent_ids: &[String],
    nodes: &HashMap<String, AgentNode>,
    edges: &HashMap<EdgeKey, Edge>,
    positions: &mut HashMap<String, Position>,
    params: &SimParams,
) -> f64 {
    let mut bodies: Vec<Body> = agent_ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let p = positions.get(id)?;
            Some(Body {
                index,
                x: p.x,
                y: p.y,
                vx: p.vx,
                vy: p.vy,
                mass: p.mass,
                pinned: p.pinned,
                workstream: nodes.get(id).and_then(|n| n.workstream.as_deref()),
            })
        })
        .collect();
    apply_repulsion(&mut bodies, params);
    apply_workstream_clustering(&mut bodies, params);
    for body in &bodies {
        if let Some(p) = positions.get_mut(&agent_ids[body.index]) {
            p.vx = body.vx;
            p.vy = body.vy;
        }
    }
    apply_springs(edges, positions, params);

    let mut max_speed = 0.0_f64;
    for id in agent_ids {
        let Some(p) = positions.get_mut(id) else {
            continue;
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Edge;

    type Scene = (
        Vec<String>,
        HashMap<String, AgentNode>,
        HashMap<EdgeKey, Edge>,
        HashMap<String, Position>,
    );

    fn scene() -> Scene {
        // `ghost` has no position, so body indices differ from loop indices.
        let agents = [
            ("ghost", None, Some(Some("ws"))),
            ("a", Some((0.0, 0.0, 1.0, false)), Some(None)),
            ("b", Some((0.0, 0.0, 2.0, false)), Some(None)),
            ("pin", Some((40.0, -30.0, 50.0, true)), Some(Some("ws"))),
            ("w1", Some((120.0, 60.0, 1.0, false)), Some(Some("ws"))),
            ("w2", Some((-90.0, 150.0, 1.5, false)), Some(Some("ws"))),
            (
                "other",
                Some((-200.0, -100.0, 1.0, false)),
                Some(Some("other")),
            ),
            ("orphan", Some((300.0, 10.0, 1.0, false)), None),
        ];
        let mut scene: Scene = Default::default();
        for (id, position, node) in agents {
            scene.0.push(id.to_owned());
            if let Some((x, y, mass, pinned)) = position {
                let p = Position {
                    x,
                    y,
                    vx: 0.5,
                    vy: -0.25,
                    mass,
                    pinned,
                };
                scene.3.insert(id.to_owned(), p);
            }
            if let Some(workstream) = node {
                let node = AgentNode {
                    id: id.to_owned(),
                    workstream: workstream.map(str::to_owned),
                    ..AgentNode::default()
                };
                scene.1.insert(id.to_owned(), node);
            }
        }
        for (from, to) in [("a", "w1"), ("pin", "orphan")] {
            let edge = Edge {
                from: from.into(),
                to: to.into(),
                ..Edge::default()
            };
            scene.2.insert((from.into(), to.into()), edge);
        }
        scene
    }

    // Bit-exact: pins pair order, the index nudge and write-back before springs.
    #[test]
    fn three_ticks_match_the_reference_trajectory() {
        let params = SimParams::default();
        let (ids, nodes, edges, mut positions) = scene();
        let mut speed = 0.0;
        for _ in 0..3 {
            speed = tick(&ids, &nodes, &edges, &mut positions, &params);
        }
        assert_eq!(speed, 4.097833460385701);
        let expected = [
            (
                "a",
                [
                    -7.57633234260012,
                    -3.807635864042572,
                    -3.712851095109749,
                    -1.7340633825206577,
                ],
            ),
            (
                "b",
                [
                    1.103963159697952,
                    0.292026474126281,
                    0.6282309038566547,
                    0.3162534744765345,
                ],
            ),
            ("pin", [40.0, -30.0, 0.0, 0.0]),
            (
                "w1",
                [
                    126.43121156295727,
                    62.838731444696116,
                    2.4233587298473322,
                    1.1731147603219125,
                ],
            ),
            (
                "w2",
                [
                    -89.51102953795328,
                    149.77161498492143,
                    0.08380229868626383,
                    -0.03508954347952443,
                ],
            ),
            (
                "other",
                [
                    -199.63420399886851,
                    -100.26027441268961,
                    0.0328888097495855,
                    -0.04839509301503772,
                ],
            ),
            (
                "orphan",
                [
                    294.03016385692,
                    8.779574321527715,
                    -2.5282684564770266,
                    -0.4358678575197039,
                ],
            ),
        ];
        assert_eq!(positions.len(), expected.len(), "ghost has no position");
        for (id, want) in expected {
            let p = &positions[id];
            assert_eq!([p.x, p.y, p.vx, p.vy], want, "{id}");
        }
    }
}
