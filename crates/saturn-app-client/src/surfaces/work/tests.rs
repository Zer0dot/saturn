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
    layout(&members, &p, &BTreeSet::new())
}
fn layer(m: &MapLayout, id: &str) -> usize {
    m.node(id).unwrap().layer
}
fn centre(m: &MapLayout, id: &str) -> f64 {
    m.node(id).unwrap().left + NODE_WIDTH / 2.
}
fn edge<'a>(m: &'a MapLayout, f: &str, t: &str) -> &'a MapEdge {
    m.edges.iter().find(|e| e.from == f && e.to == t).unwrap()
}
#[test]
fn base_scenario_layers_down_by_waits_on_without_back_edges() {
    let m = map(&[("dave", "ui"), ("ui", "reviewer"), ("atlas", "reviewer")]);
    assert_eq!(m.nodes.len(), 4);
    assert_eq!((layer(&m, "atlas"), layer(&m, "dave")), (0, 0));
    assert_eq!(layer(&m, "ui"), 1);
    assert_eq!(layer(&m, "reviewer"), 2);
    assert!(m.edges.iter().all(|e| !e.back));
    assert_eq!(m.edges.len(), 3);
    // UI delivery sits under Dave; Reviewer under its nearest parent.
    assert_eq!(centre(&m, "ui"), centre(&m, "dave"));
    assert_eq!(centre(&m, "reviewer"), centre(&m, "ui"));
    // Atlas's row-skipping edge has a clear column: straight drop, no gutter.
    let atlas = edge(&m, "atlas", "reviewer");
    assert_eq!(atlas.path.matches('H').count(), 1);
    assert!(atlas
        .path
        .starts_with(&format!("M{} ", centre(&m, "atlas"))));
}

#[test]
fn transitive_waits_are_never_drawn() {
    let m = map(&[("dave", "ui"), ("ui", "reviewer"), ("atlas", "ui")]);
    let drawn: BTreeSet<_> = m
        .edges
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(
        drawn,
        [("atlas", "ui"), ("dave", "ui"), ("ui", "reviewer")].into()
    );
    assert!(m
        .edges
        .iter()
        .all(|e| e.from != "atlas" || e.to != "reviewer"));
}

#[test]
fn shared_dependency_is_drawn_once_with_merging_lines() {
    let m = map(&[
        ("dave", "ui"),
        ("ui", "reviewer"),
        ("atlas", "ui"),
        ("atlas", "reviewer"),
    ]);
    assert_eq!(m.nodes.iter().filter(|n| n.id == "reviewer").count(), 1);
    assert_eq!(m.edges.iter().filter(|e| e.to == "reviewer").count(), 2);
    // UI delivery centres between its two waiters; the skip routes by rule.
    assert_eq!(
        centre(&m, "ui"),
        (centre(&m, "atlas") + centre(&m, "dave")) / 2.
    );
    let skip = edge(&m, "atlas", "reviewer");
    let ui = centre(&m, "ui");
    let atlas = centre(&m, "atlas");
    let jogs = skip.path.matches('H').count() == 2;
    assert_eq!(jogs, (ui - atlas).abs() < NODE_WIDTH / 2. + 4.);
}

#[test]
fn row_skip_blocked_by_an_agent_in_its_column_jogs_to_its_own_gutter() {
    let m = map(&[("dave", "ui"), ("ui", "reviewer"), ("dave", "reviewer")]);
    assert_eq!(centre(&m, "ui"), centre(&m, "dave"));
    let skip = edge(&m, "dave", "reviewer");
    assert_eq!(skip.path.matches('H').count(), 2, "{}", skip.path);
    let gutter: f64 = skip
        .path
        .split('H')
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        gutter > centre(&m, "dave") + NODE_WIDTH / 2.,
        "right gutter: {gutter}"
    );
    assert!(gutter < m.width);
    // Plain edges stay down-across-down.
    assert_eq!(edge(&m, "dave", "ui").path.matches('H').count(), 1);
}

#[test]
fn two_agent_cycle_has_one_back_edge_routed_around_the_right() {
    let m = map(&[("atlas", "lyra"), ("lyra", "atlas")]);
    let back: Vec<_> = m.edges.iter().filter(|e| e.back).collect();
    assert_eq!(back.len(), 1);
    assert_eq!(
        (back[0].from.as_str(), back[0].to.as_str()),
        ("lyra", "atlas")
    );
    assert_eq!((layer(&m, "atlas"), layer(&m, "lyra")), (0, 1));
    let right_x: f64 = back[0]
        .path
        .split(" Q")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(right_x > centre(&m, "atlas").max(centre(&m, "lyra")) + NODE_WIDTH / 2.);
    assert!(right_x < m.width);
}

#[test]
fn layout_is_independent_of_input_order_and_identical_for_every_member() {
    let edges = [
        ("dave", "ui"),
        ("ui", "reviewer"),
        ("atlas", "reviewer"),
        ("reviewer", "dave"),
    ];
    let reference = map(&edges);
    let mut reversed = edges;
    reversed.reverse();
    assert_eq!(map(&reversed), reference);
    // Selection is not an input: the same group yields the same layout for
    // every member, so only the highlight can change.
    for _member in ["atlas", "dave", "reviewer", "ui"] {
        assert_eq!(map(&edges), reference);
    }
    // Removing a fulfilled callback relayouts from the group alone.
    let fewer = map(&edges[..3]);
    assert_eq!(fewer.edges.len(), 3);
}

#[test]
fn no_node_enters_the_hint_strip_and_viewport_caps_at_260() {
    let m = map(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")]);
    let bottom = m.nodes.iter().map(|n| n.top + 32.).fold(0., f64::max);
    assert!(bottom <= m.height);
    assert_eq!(m.viewport_height(), MAX_VIEWPORT + HINT_STRIP);
    let small = map(&[("a", "b")]);
    assert_eq!(small.viewport_height(), small.height + 28. + HINT_STRIP);
}

#[test]
fn fit_centers_nodes_and_routed_edges_instead_of_unused_plane_space() {
    let cases = [
        (map(&[("a", "c"), ("b", "d"), ("d", "c")]), (6., 186.)),
        (map(&[("a", "b"), ("b", "a")]), (6., 96.)),
        (map(&[("a", "b"), ("b", "c"), ("a", "c")]), (6., 104.)),
        (
            map(&[("a", "c"), ("c", "d"), ("a", "d"), ("b", "e"), ("e", "d")]),
            (8., 208.),
        ),
    ];
    for (map, (left, right)) in cases {
        assert_eq!(map.content_x, (left, right));
        for width in [142., 285., 355., 565.] {
            let fit = Camera::fit(
                map.content_x,
                map.height,
                Viewport {
                    width,
                    height: map.viewport_height(),
                    strip: HINT_STRIP,
                },
            );
            let left_margin = fit.x + left * fit.zoom;
            let right_margin = width - (fit.x + right * fit.zoom);
            assert!((left_margin - right_margin).abs() < 1e-9);
            assert!(left_margin >= 14. - 1e-9);
        }
    }
}

#[test]
fn reveal_of_outer_nodes_keeps_a_width_limited_camera_fitted() {
    let map = map(&[("a", "e"), ("b", "e"), ("c", "e"), ("d", "e")]);
    let view = Viewport {
        width: 285.,
        height: map.viewport_height(),
        strip: HINT_STRIP,
    };
    let fit = Camera::fit(map.content_x, map.height, view);
    assert!(fit.zoom < 1.);
    for id in ["a", "d"] {
        let node = map.node(id).unwrap();
        let bounds = (node.left, node.top, NODE_WIDTH, 52.);
        assert_eq!(fit.reveal(bounds, view), fit);
    }
}

#[test]
fn camera_fits_never_above_one_and_clamps_pan_and_zoom() {
    let view = Viewport {
        width: 300.,
        height: 200.,
        strip: HINT_STRIP,
    };
    let small = Camera::fit((0., 100.), 60., view);
    assert_eq!(small.zoom, 1.);
    assert!(small.fit);
    let big = Camera::fit((0., 2000.), 2000., view);
    assert_eq!(big.zoom, MIN_ZOOM);
    let z = small.zoom_at(150., 100., 5., (100., 60.), view);
    assert_eq!(z.zoom, MAX_ZOOM);
    assert!(!z.fit);
    let far = small.pan(-10_000., 10_000., (100., 60.), view);
    assert_eq!(far.x, 48. - 100.);
    assert_eq!(far.y, 200. - 48.);
    assert_eq!(Camera::wheel_factor(-1000.), 1.1);
    assert_eq!(Camera::wheel_factor(1000.), 0.9);
    // Zoom keeps the point under the pointer fixed.
    let c = Camera {
        x: 10.,
        y: 10.,
        zoom: 1.,
        fit: false,
    };
    let z = c.zoom_at(
        110.,
        60.,
        1.1,
        (1000., 1000.),
        Viewport {
            width: 1000.,
            height: 1000.,
            strip: 0.,
        },
    );
    assert!(((110. - z.x) / z.zoom - 100.).abs() < 1e-9);
}

#[test]
fn reveal_pans_only_enough_and_leaves_visible_nodes_alone() {
    let view = Viewport {
        width: 300.,
        height: 200.,
        strip: HINT_STRIP,
    };
    let c = Camera {
        x: 0.,
        y: 0.,
        zoom: 1.,
        fit: true,
    };
    assert_eq!(c.reveal((50., 50., 84., 32.), view), c);
    let moved = c.reveal((400., 50., 84., 32.), view);
    assert_eq!(moved.x, 300. - 14. - 400. - 84.);
    assert!(!moved.fit);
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
    assert_eq!(from_a.group_key(), "a b c");
    assert_eq!(from_a.layout(), from_c.layout());
    assert_eq!(from_a.group_key(), from_c.group_key());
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
        !html.contains("work-map-fit"),
        "fit button only when off-fit"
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
