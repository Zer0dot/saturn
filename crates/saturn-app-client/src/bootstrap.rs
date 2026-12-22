//! Bootstrap/layout helpers for `App`: camera auto-fit, offline mock graph,
//! GitHub OAuth error-code → toast mapping. Operate on signals passed in.

pub mod operator;

use dioxus::prelude::*;
use std::collections::HashMap;

use crate::models::{
    AgentNode, AgentStatus, Camera, CameraState, Edge, GraphState, NodePositions, Position,
    ToastKind,
};
use saturn_app_client::dom::{by_id, window};

/// Map a Saturn GitHub App error code (arriving via `?github_auth=error&code=...`)
/// to a user-facing toast message. Falls back to showing the raw code.
pub fn github_error_toast(code: &str) -> (ToastKind, String) {
    match code {
        "install_denied" => (ToastKind::Info, "GitHub App install cancelled".into()),
        "provision_denied" => (ToastKind::Info, "GitHub App setup cancelled".into()),
        "already_provisioned" => (ToastKind::Info, "A GitHub App is already set up".into()),
        "invalid_state" | "missing_installation" | "bad_installation" | "missing_code" => (
            ToastKind::Error,
            "GitHub authentication failed — please try again".into(),
        ),
        "session_lost" | "session_mismatch" => (
            ToastKind::Error,
            "Your session changed mid-setup — please sign in and try again".into(),
        ),
        "conversion_failed" => (
            ToastKind::Error,
            "GitHub couldn't create the App — please try again".into(),
        ),
        "installation_fetch_failed" => (
            ToastKind::Error,
            "GitHub API unreachable — try again later".into(),
        ),
        "db_error" => (
            ToastKind::Error,
            "Could not save GitHub connection — try again".into(),
        ),
        other => (
            ToastKind::Error,
            format!("GitHub connection failed: {other}"),
        ),
    }
}

/// Fit the camera to the current layout. `right_inset` is viewport width
/// covered by the chat drawer — the fit centers in what's left. Returns false
/// without touching the camera when there is nothing to fit or `#canvas` has
/// no laid-out area yet (unmounted, hidden, or unstyled) — callers may retry.
pub fn fit_to_viewport(
    positions: &Signal<NodePositions>,
    cam: &mut Signal<CameraState>,
    right_inset: f64,
) -> bool {
    let Some(bounds) = layout_bounds(&positions.read().positions) else {
        return false;
    };
    let Some((vw, vh)) = canvas_viewport() else {
        return false;
    };
    let Some(camera) = fit_camera(bounds, vw, vh, right_inset) else {
        return false;
    };
    cam.write().jump_to(camera);
    true
}

fn canvas_viewport() -> Option<(f64, f64)> {
    let el = by_id("canvas")?;
    let flex_grow = window()?
        .get_computed_style(&el)
        .ok()??
        .get_property_value("flex-grow")
        .ok()?;
    let rect = el.get_bounding_client_rect();
    settled_viewport(&flex_grow, rect.width(), rect.height())
}

/// Viewport gated on the canvas svg's `flex-1` having applied: before the
/// stylesheet parses, the svg sits at the UA-default 300×150 — a nonzero
/// rect that would fit (and latch) a garbage camera.
fn settled_viewport(flex_grow: &str, w: f64, h: f64) -> Option<(f64, f64)> {
    (flex_grow == "1").then_some((w, h))
}

/// World-space bounding box over all node positions; `None` when empty.
fn layout_bounds(positions: &HashMap<String, Position>) -> Option<(f64, f64, f64, f64)> {
    if positions.is_empty() {
        return None;
    }
    let init = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    Some(positions.values().fold(init, |(x0, y0, x1, y1), p| {
        (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y))
    }))
}

/// Camera centering the padded `bounds` in the `vw`×`vh` viewport left of
/// `right_inset`, zoom clamped to 0.5–3×. `None` for a degenerate viewport
/// (0×0 hidden/unmeasured canvas): its garbage camera must not latch.
fn fit_camera(bounds: (f64, f64, f64, f64), vw: f64, vh: f64, right_inset: f64) -> Option<Camera> {
    let vw = vw - right_inset;
    if vw <= 0.0 || vh <= 0.0 {
        return None;
    }
    let padding = 80.0;
    let (min_x, min_y, max_x, max_y) = bounds;
    let (min_x, min_y) = (min_x - padding, min_y - padding);
    let (max_x, max_y) = (max_x + padding, max_y + padding);
    let zoom = (vw / (max_x - min_x))
        .min(vh / (max_y - min_y))
        .clamp(0.5, 3.0);
    let cx = (min_x + max_x) / 2.0;
    let cy = (min_y + max_y) / 2.0;
    Some(Camera {
        x: vw / 2.0 - cx * zoom,
        y: vh / 2.0 - cy * zoom,
        zoom,
    })
}

/// Auto-fit latch decision. `fit` is `None` until a valid fit latched, then
/// `Some(seeded_at_fit)`. A fallback fit (pre-Welcome, `seeded` false) earns
/// exactly one refit when the first Welcome later restores the stored layout,
/// which may sit outside the fallback-fitted viewport.
pub fn should_auto_fit(fit: Option<bool>, authoritative: bool, empty: bool, seeded: bool) -> bool {
    if !authoritative || empty {
        return false;
    }
    match fit {
        None => true,
        Some(fit_seeded) => !fit_seeded && seeded,
    }
}

pub fn mock_graph() -> (GraphState, NodePositions) {
    let agent = |id: &str, title: &str, role: &str, parent: Option<&str>| {
        AgentNode::new(
            id.into(),
            title.into(),
            Some(role.into()),
            parent.map(Into::into),
            None,
        )
    };
    let mut a1 = agent("a1", "orchestrator", "coordinator", None);
    a1.status = AgentStatus::Executing;
    a1.inbox_count = 3;
    let mut a2 = agent("a2", "researcher", "code_review", Some("a1"));
    a2.workstream = Some("ws-auth".into());
    let mut a3 = agent("a3", "writer", "documentation", Some("a1"));
    a3.workstream = Some("ws-auth".into());
    a3.inbox_count = 1;
    let mut a4 = agent("a4", "reviewer", "qa", Some("a2"));
    a4.status = AgentStatus::Terminated;
    let mut a5 = agent("a5", "deployer", "ops", Some("a1"));
    a5.status = AgentStatus::Executing;
    a5.workstream = Some("ws-deploy".into());
    let mut nodes = HashMap::new();
    let mut positions = HashMap::new();
    for (node, x, y) in [
        (a1, 0.0, 0.0),
        (a2, 150.0, -120.0),
        (a3, 150.0, 120.0),
        (a4, 300.0, -60.0),
        (a5, 300.0, 60.0),
    ] {
        positions.insert(node.id.clone(), Position::at(x, y));
        nodes.insert(node.id.clone(), node);
    }

    let edge = |from: &str, to: &str, message_count, is_spawn| Edge {
        message_count,
        is_spawn,
        ..Edge::new(from.into(), to.into())
    };
    let mut asked = edge("a2", "a4", 3, false);
    asked.pending_callbacks.insert("mock-cb-1".into());
    asked.pending_callback_count = 1;
    let edges = [
        edge("a1", "a2", 12, true),
        edge("a1", "a3", 8, true),
        asked,
        edge("a1", "a5", 2, true),
        edge("a2", "a3", 1, false),
    ]
    .into_iter()
    .map(|e| ((e.from.clone(), e.to.clone()), e))
    .collect();

    (
        GraphState { nodes, edges },
        NodePositions {
            positions,
            // Offline-only fallback: these positions are canonical, render immediately.
            authoritative: true,
            seeded: false,
            display_ready: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{fit_camera, github_error_toast, mock_graph, settled_viewport, should_auto_fit};
    use crate::models::{AgentStatus, ToastKind};

    #[test]
    fn mock_graph_matches_the_offline_fixture() {
        let (graph, positions) = mock_graph();
        for (id, status, inbox, workstream, at) in [
            ("a1", AgentStatus::Executing, 3, None, (0.0, 0.0)),
            ("a2", AgentStatus::Idle, 0, Some("ws-auth"), (150.0, -120.0)),
            ("a3", AgentStatus::Idle, 1, Some("ws-auth"), (150.0, 120.0)),
            ("a4", AgentStatus::Terminated, 0, None, (300.0, -60.0)),
            (
                "a5",
                AgentStatus::Executing,
                0,
                Some("ws-deploy"),
                (300.0, 60.0),
            ),
        ] {
            let node = &graph.nodes[id];
            assert_eq!(node.status, status, "{id}");
            assert_eq!(node.inbox_count, inbox, "{id}");
            assert_eq!(node.workstream.as_deref(), workstream, "{id}");
            let p = &positions.positions[id];
            assert_eq!((p.x, p.y), at, "{id}");
        }
        assert_eq!(graph.nodes.len(), 5);
        assert_eq!(graph.edges.len(), 5);
        for (from, to, count, spawn, callbacks) in [
            ("a1", "a2", 12, true, 0),
            ("a1", "a3", 8, true, 0),
            ("a2", "a4", 3, false, 1),
            ("a1", "a5", 2, true, 0),
            ("a2", "a3", 1, false, 0),
        ] {
            let edge = &graph.edges[&(from.to_string(), to.to_string())];
            assert_eq!(edge.message_count, count, "{from}->{to}");
            assert_eq!(edge.is_spawn, spawn, "{from}->{to}");
            assert_eq!(edge.pending_callback_count, callbacks, "{from}->{to}");
            assert_eq!(edge.pending_callbacks.len(), callbacks as usize);
        }
        assert!(graph.edges[&("a2".into(), "a4".into())]
            .pending_callbacks
            .contains("mock-cb-1"));
        assert!(positions.authoritative && positions.display_ready && !positions.seeded);
    }

    #[test]
    fn viewport_rejected_until_flex_grow_applies() {
        // UA-default 300×150 svg rect before the stylesheet parses: nonzero,
        // so only the computed flex-grow distinguishes it from a real layout.
        assert_eq!(settled_viewport("0", 300.0, 150.0), None);
        assert_eq!(settled_viewport("", 300.0, 150.0), None);
        assert_eq!(settled_viewport("1", 1600.0, 900.0), Some((1600.0, 900.0)));
    }

    #[test]
    fn fit_camera_centers_and_zooms_known_bounds() {
        // Bounds 400×300 pad to 560×460; a 1120×920 viewport zooms exactly 2×.
        let cam = fit_camera((0.0, 0.0, 400.0, 300.0), 1120.0, 920.0, 0.0).unwrap();
        assert_eq!(cam.zoom, 2.0);
        // Graph center (200,150) lands at viewport center.
        assert_eq!(cam.x, 1120.0 / 2.0 - 200.0 * 2.0);
        assert_eq!(cam.y, 920.0 / 2.0 - 150.0 * 2.0);
    }

    #[test]
    fn drawer_inset_centers_fit_in_uncovered_width() {
        // A 560px chat drawer leaves 560×920: zoom drops to 1× and the graph
        // center lands mid-uncovered-area, not mid-window.
        let cam = fit_camera((0.0, 0.0, 400.0, 300.0), 1120.0, 920.0, 560.0).unwrap();
        assert_eq!(cam.zoom, 1.0);
        assert_eq!(cam.x, (1120.0 - 560.0) / 2.0 - 200.0);
        // A drawer covering the whole width leaves nothing to fit into.
        assert_eq!(
            fit_camera((0.0, 0.0, 400.0, 300.0), 560.0, 920.0, 560.0),
            None
        );
    }

    #[test]
    fn fit_camera_clamps_zoom_range() {
        // Single point pads to 160×160 → raw zoom 7.5 clamps to the 3× ceiling.
        let cam = fit_camera((0.0, 0.0, 0.0, 0.0), 1200.0, 1200.0, 0.0).unwrap();
        assert_eq!(cam.zoom, 3.0);
        // Huge graph clamps to the 0.5× floor instead of vanishing.
        let cam = fit_camera((0.0, 0.0, 100_000.0, 100_000.0), 1200.0, 700.0, 0.0).unwrap();
        assert_eq!(cam.zoom, 0.5);
    }

    #[test]
    fn fit_camera_rejects_unlaid_out_viewport() {
        // A 0×0 rect (hidden/unstyled canvas) must never produce a fit to latch.
        for (vw, vh) in [(0.0, 0.0), (0.0, 700.0), (1200.0, 0.0)] {
            assert_eq!(fit_camera((0.0, 0.0, 100.0, 100.0), vw, vh, 0.0), None);
        }
    }

    #[test]
    fn auto_fit_latch_table() {
        // (latched fit, authoritative, empty, seeded) → refit?
        for (fit, authoritative, empty, seeded, expected) in [
            (None, false, false, false, false),
            (None, true, true, false, false),
            (None, true, false, false, true),
            (None, true, false, true, true),
            // A fallback fit earns exactly one refit on the first seeded Welcome.
            (Some(false), true, false, true, true),
            (Some(false), true, false, false, false),
            // A seeded fit is final.
            (Some(true), true, false, true, false),
            (Some(true), true, false, false, false),
        ] {
            assert_eq!(
                should_auto_fit(fit, authoritative, empty, seeded),
                expected,
                "{fit:?} {authoritative} {empty} {seeded}"
            );
        }
    }

    #[test]
    fn github_error_toast_maps_install_and_manifest_labels() {
        // Cancel / already-done are informational, not errors.
        for label in ["install_denied", "provision_denied", "already_provisioned"] {
            assert!(
                matches!(github_error_toast(label), (ToastKind::Info, _)),
                "{label} should be Info"
            );
        }
        for label in [
            "invalid_state",
            "missing_installation",
            "bad_installation",
            "missing_code",
            "session_mismatch",
            "session_lost",
            "conversion_failed",
            "installation_fetch_failed",
            "db_error",
        ] {
            let (kind, msg) = github_error_toast(label);
            assert!(matches!(kind, ToastKind::Error), "{label} should be Error");
            assert!(!msg.contains(label), "{label} fell through to the fallback");
        }
        let (kind, msg) = github_error_toast("some_unmapped_code");
        assert!(matches!(kind, ToastKind::Error));
        assert!(
            msg.contains("some_unmapped_code"),
            "fallback echoes the code"
        );
    }
}
