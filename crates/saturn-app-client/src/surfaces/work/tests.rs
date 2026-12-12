use super::*;
use std::collections::BTreeSet;

fn pairs(edges: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    edges
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}
fn map(edges: &[(&str, &str)]) -> MapLayout {
    let p = pairs(edges);
    let members = p.iter().flat_map(|(a, b)| [a.clone(), b.clone()]).collect();
    layout(&members, &p, None)
}
#[test]
fn inner_orbit_prioritizes_shared_dependencies_then_id() {
    let m = map(&[("a", "hub"), ("b", "hub"), ("hub", "c"), ("hub", "d")]);
    let inner: Vec<_> = m
        .nodes
        .iter()
        .filter(|n| n.ring == 1)
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(inner, ["a", "b", "hub"]);
    assert_eq!(m.edges.len(), 4);
    assert!(m.edges.iter().all(|e| e.from == "hub" || e.to == "hub"));
}

#[test]
fn only_direct_in_group_cycle_links_are_marked() {
    let members = ["a", "b", "c", "d", "e"].map(String::from).into();
    let p = pairs(&[
        ("a", "b"),
        ("b", "c"),
        ("c", "a"),
        ("c", "d"),
        ("d", "e"),
        ("e", "d"),
        ("a", "a"),
        ("e", "outside"),
    ]);
    let m = layout(&members, &p, None);
    assert_eq!(m.edges.len(), 6);
    let plain: Vec<_> = m
        .edges
        .iter()
        .filter(|e| !e.cycle)
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(plain, [("c", "d")]);
}

#[test]
fn reciprocal_waits_curve_apart_and_stop_outside_the_target() {
    let m = map(&[("a", "b"), ("b", "a")]);
    let a = m.edges[0].path(1.);
    let b = m.edges[1].path(1.);
    let control_y = |s: &str| {
        s.split_once('Q')
            .unwrap()
            .1
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    assert!(control_y(&a) * control_y(&b) < 0.);
    for z in [0.25, 0.6, 1., 3.] {
        let (w, h, _) = node_dims(z);
        for edge in &m.edges {
            let target = m.node(&edge.to).unwrap();
            let path = edge.path(z);
            let mut end = path
                .split_whitespace()
                .rev()
                .map(|n| n.parse::<f64>().unwrap());
            let (y, x) = (end.next().unwrap(), end.next().unwrap());
            assert!((x - target.x).abs() * z > w / 2. || (y - target.y).abs() * z > h / 2.);
        }
    }
}

#[test]
fn live_additions_use_nearby_free_sites_without_moving_survivors() {
    let before = map(&[("a", "b"), ("b", "c"), ("c", "d")]);
    let members = ["a", "b", "c", "e"].map(String::from).into();
    let p = pairs(&[("a", "b"), ("b", "c"), ("a", "e")]);
    let after = layout(&members, &p, Some(&before));
    for id in ["a", "b", "c"] {
        assert_eq!(before.node(id), after.node(id));
    }
    assert!(after.node("d").is_none());
    let e = after.node("e").unwrap();
    let a = after.node("a").unwrap();
    assert!((e.x - a.x).hypot(e.y - a.y) < 150.);
}

#[test]
fn large_orbits_stay_separated_as_waits_accumulate() {
    let mut previous = None;
    for size in [64, 80, 100] {
        let p: BTreeSet<_> = (1..size)
            .map(|i| ((i - 1).to_string(), i.to_string()))
            .collect();
        let members = (0..size).map(|i| i.to_string()).collect();
        let m = layout(&members, &p, previous.as_ref());
        assert_eq!(m.nodes.len(), size);
        for (i, a) in m.nodes.iter().enumerate() {
            let radius = (a.x / RING_X).hypot(a.y / RING_Y);
            assert!((radius - a.ring as f64).abs() < 1e-8);
            for b in &m.nodes[..i] {
                assert!((a.x - b.x).abs() >= 92. || (a.y - b.y).abs() >= 59.);
            }
        }
        previous = Some(m);
    }
}

fn graph(edges: &[(&str, &str)]) -> crate::work_graph::WorkGraph {
    use crate::work_graph::{WorkAgent, WorkEdge, WorkGraph, WorkSnapshot};
    let mut ids: Vec<&str> = edges.iter().flat_map(|(a, b)| [*a, *b]).collect();
    ids.extend(["loner"]);
    ids.sort();
    ids.dedup();
    WorkGraph::from_snapshot(WorkSnapshot {
        agents: ids
            .iter()
            .map(|id| WorkAgent {
                id: id.to_string(),
                name: id.to_uppercase(),
                status: "working".into(),
            })
            .collect(),
        edges: edges
            .iter()
            .enumerate()
            .map(|(i, (f, t))| WorkEdge {
                callback_id: format!("cb{i}"),
                from: f.to_string(),
                to: t.to_string(),
                created_at: "2026-11-16T00:00:00Z".into(),
            })
            .collect(),
    })
}

fn row(agent: &crate::work_graph::WorkAgent) -> crate::surfaces::shell::AgentRow {
    use crate::surfaces::shell::{AgentRow, AgentStatus, AvatarShape};
    AgentRow {
        avatar_src: None,
        id: agent.id.clone(),
        name: agent.name.clone(),
        role: String::new(),
        initial: agent.name[..1].to_owned(),
        shape: AvatarShape::Circle,
        depth: 0,
        status: AgentStatus::Idle,
        stale: false,
        favorite: false,
    }
}

#[test]
fn projection_is_the_wait_group_and_layout_ignores_selection() {
    let g = graph(&[("a", "b"), ("b", "c"), ("x", "y")]);
    assert!(WorkMapModel::project(&g, "loner", "m", row).is_none());
    let from_a = WorkMapModel::project(&g, "a", "m", row).unwrap();
    let from_c = WorkMapModel::project(&g, "c", "m", row).unwrap();
    assert_eq!(from_a.members().len(), 3);
    assert_eq!(from_a.layout(), from_c.layout());
    assert_eq!(from_a.members(), from_c.members());
}

#[test]
fn edge_rank_paints_highlight_over_plain() {
    assert_eq!(edge_rank("a", "b", "a"), (1, "work-map-edge is-hot"));
    assert_eq!(edge_rank("b", "a", "a"), (1, "work-map-edge is-hot"));
    assert_eq!(edge_rank("b", "c", "a"), (0, "work-map-edge"));
}

#[test]
fn reciprocal_callbacks_render_both_arrows_without_error_styling() {
    use crate::surfaces::shell::AgentStatus;
    use dioxus::prelude::*;
    fn root() -> Element {
        let g = graph(&[("a", "b"), ("b", "a"), ("c", "b")]);
        let model = WorkMapModel::project(&g, "a", "m", |agent| {
            let mut row = row(agent);
            if agent.id == "c" {
                row.status = AgentStatus::Error;
            }
            row
        })
        .unwrap();
        rsx! { WorkMap { model, on_select: move |_: String| {} } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains(r#"data-switch-members="a b c""#), "{html}");
    assert!(html.contains(r#"role="group""#));
    assert!(html.contains(r#"aria-current="true""#));
    assert!(html.contains(r#"aria-label="A, Idle""#), "{html}");
    assert!(html.contains(r#"aria-label="B, Idle""#), "{html}");
    assert!(html.contains(r#"aria-label="C, Error""#), "{html}");
    assert!(html.contains(r#"data-edge="a&#62;b""#), "{html}");
    assert!(html.contains(r#"data-edge="b&#62;a""#), "{html}");
    assert!(!html.contains("is-stuck"), "{html}");
    assert_eq!(html.matches("ui-shell-avatar-error").count(), 1);
    assert!(
        html.contains("work-map-fit"),
        "fit remains available after live changes"
    );
    assert_eq!(html.matches("work-map-node").count(), 3);
}

#[test]
fn zoom_hint_starts_off_and_names_why_it_is_up() {
    use super::view::Hint;
    assert_eq!(
        [Hint::Off, Hint::Hover, Hint::Wheel].map(Hint::attr),
        ["false", "hover", "wheel"]
    );
    use dioxus::prelude::*;
    fn root() -> Element {
        let g = graph(&[("a", "b")]);
        let model = WorkMapModel::project(&g, "a", "m", row).unwrap();
        rsx! { WorkMap { model, on_select: move |_: String| {} } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains(r#"data-hint="false""#), "{html}");
    assert!(html.contains("+ scroll to zoom"), "{html}");
}

#[test]
fn fit_contains_every_agent_and_pointer_zoom_preserves_its_world_point() {
    let m = map(&[("a", "b"), ("a", "c"), ("a", "d"), ("d", "c"), ("a", "e")]);
    let view = Viewport {
        width: 310.,
        height: 154.,
    };
    let bounds = m.bounds();
    let camera = Camera::fit(bounds, view);
    let (x, y) = camera.origin(view);
    let (w, h, _) = node_dims(camera.zoom);
    for n in &m.nodes {
        assert!((w / 2. ..=view.width - w / 2.).contains(&(x + n.x * camera.zoom)));
        assert!((h / 2. ..=view.height - h / 2.).contains(&(y + n.y * camera.zoom)));
    }
    let next = camera.zoom_at(110., 90., 1.75, bounds, view);
    let (u, v) = next.origin(view);
    assert!(((110. - x) / camera.zoom - (110. - u) / next.zoom).abs() < 1e-8);
    assert!(((90. - y) / camera.zoom - (90. - v) / next.zoom).abs() < 1e-8);
    let panned = next.pan(24., -12., bounds, view);
    assert!((panned.origin(view).0 - u - 24.).abs() < 1e-8);
    let far = panned.pan(1e6, 1e6, bounds, view);
    let at = far.reveal(0., 0., view).origin(view);
    assert!(at.0 <= view.width - 39. && at.1 <= view.height - 25.);
}
