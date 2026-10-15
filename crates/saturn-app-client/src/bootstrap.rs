//! Bootstrap/layout helpers for `App`: camera auto-fit, offline mock graph,
//! GitHub OAuth error-code → toast mapping. Operate on signals passed in.

pub mod operator;

use dioxus::prelude::*;
use std::collections::{HashMap, HashSet};

use crate::models::{
    AgentNode, AgentStatus, Camera, Edge, EdgeKey, GraphState, NodePositions, Position, ToastKind,
    UiState,
};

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
    ui: &mut Signal<UiState>,
    right_inset: f64,
) -> bool {
    let Some(bounds) = layout_bounds(&positions.read().positions) else {
        return false;
    };
    let Some((vw, vh)) = canvas_viewport() else {
        return false;
    };
    let Some(camera) = fit_camera_inset(bounds, vw, vh, right_inset) else {
        return false;
    };
    let mut ui_w = ui.write();
    ui_w.camera = camera;
    // Sync parallax tracker so the backdrop snaps to the new camera offset.
    ui_w.parallax_pan = (ui_w.camera.x, ui_w.camera.y);
    ui_w.camera_anim_id = None;
    true
}

fn canvas_viewport() -> Option<(f64, f64)> {
    let window = web_sys::window()?;
    let el = window.document()?.get_element_by_id("canvas")?;
    let flex_grow = window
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
pub fn settled_viewport(flex_grow: &str, w: f64, h: f64) -> Option<(f64, f64)> {
    (flex_grow == "1").then_some((w, h))
}

/// World-space bounding box over all node positions; `None` when empty.
fn layout_bounds(positions: &HashMap<String, Position>) -> Option<(f64, f64, f64, f64)> {
    if positions.is_empty() {
        return None;
    }
    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;
    for pos in positions.values() {
        min_x = min_x.min(pos.x);
        min_y = min_y.min(pos.y);
        max_x = max_x.max(pos.x);
        max_y = max_y.max(pos.y);
    }
    Some((min_x, min_y, max_x, max_y))
}

/// Fit into the viewport width left of `right_inset` (span the drawer covers).
pub fn fit_camera_inset(
    bounds: (f64, f64, f64, f64),
    vw: f64,
    vh: f64,
    right_inset: f64,
) -> Option<Camera> {
    fit_camera(bounds, vw - right_inset, vh)
}

/// Camera centering the padded `bounds` in a `vw`×`vh` viewport, zoom clamped
/// to 0.5–3×. `None` for a degenerate viewport (0×0 hidden/unmeasured canvas):
/// fitting against it would produce a garbage camera that must not latch.
pub fn fit_camera(bounds: (f64, f64, f64, f64), vw: f64, vh: f64) -> Option<Camera> {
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
    let mut nodes = HashMap::new();
    let mut pos_map: HashMap<String, Position> = HashMap::new();

    let mut orch = AgentNode::new(
        "a1".into(),
        "orchestrator".into(),
        Some("coordinator".into()),
        None,
        None,
    );
    orch.status = AgentStatus::Executing;
    orch.inbox_count = 3;
    nodes.insert("a1".into(), orch);
    pos_map.insert("a1".into(), Position::at(0.0, 0.0));

    let researcher = AgentNode::new(
        "a2".into(),
        "researcher".into(),
        Some("code_review".into()),
        Some("a1".into()),
        None,
    );
    nodes.insert(
        "a2".into(),
        AgentNode {
            workstream: Some("ws-auth".into()),
            ..researcher
        },
    );
    pos_map.insert("a2".into(), Position::at(150.0, -120.0));

    let mut writer = AgentNode::new(
        "a3".into(),
        "writer".into(),
        Some("documentation".into()),
        Some("a1".into()),
        None,
    );
    writer.workstream = Some("ws-auth".into());
    writer.inbox_count = 1;
    nodes.insert("a3".into(), writer);
    pos_map.insert("a3".into(), Position::at(150.0, 120.0));

    let mut reviewer = AgentNode::new(
        "a4".into(),
        "reviewer".into(),
        Some("qa".into()),
        Some("a2".into()),
        None,
    );
    reviewer.status = AgentStatus::Terminated;
    nodes.insert("a4".into(), reviewer);
    pos_map.insert("a4".into(), Position::at(300.0, -60.0));

    let mut deployer = AgentNode::new(
        "a5".into(),
        "deployer".into(),
        Some("ops".into()),
        Some("a1".into()),
        None,
    );
    deployer.status = AgentStatus::Executing;
    deployer.workstream = Some("ws-deploy".into());
    nodes.insert("a5".into(), deployer);
    pos_map.insert("a5".into(), Position::at(300.0, 60.0));

    let edge_list = vec![
        Edge {
            from: "a1".into(),
            to: "a2".into(),
            message_count: 12,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
            is_spawn: true,
            unprocessed_count: 0,
            pending_callback_count: 0,
        },
        Edge {
            from: "a1".into(),
            to: "a3".into(),
            message_count: 8,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
            is_spawn: true,
            unprocessed_count: 0,
            pending_callback_count: 0,
        },
        Edge {
            from: "a2".into(),
            to: "a4".into(),
            message_count: 3,
            last_message_at: None,
            pending_callbacks: HashSet::from(["mock-cb-1".into()]),
            is_spawn: false,
            unprocessed_count: 0,
            pending_callback_count: 1,
        },
        Edge {
            from: "a1".into(),
            to: "a5".into(),
            message_count: 2,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
            is_spawn: true,
            unprocessed_count: 0,
            pending_callback_count: 0,
        },
        Edge {
            from: "a2".into(),
            to: "a3".into(),
            message_count: 1,
            last_message_at: None,
            pending_callbacks: HashSet::new(),
            is_spawn: false,
            unprocessed_count: 0,
            pending_callback_count: 0,
        },
    ];
    let edges: HashMap<EdgeKey, Edge> = edge_list
        .into_iter()
        .map(|e| ((e.from.clone(), e.to.clone()), e))
        .collect();

    (
        GraphState { nodes, edges },
        NodePositions {
            positions: pos_map,
            // Offline-only fallback: these positions are canonical, render immediately.
            authoritative: true,
            seeded: false,
            display_ready: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{
        fit_camera, fit_camera_inset, github_error_toast, settled_viewport, should_auto_fit,
    };
    use crate::models::ToastKind;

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
        let cam = fit_camera((0.0, 0.0, 400.0, 300.0), 1120.0, 920.0).unwrap();
        assert_eq!(cam.zoom, 2.0);
        // Graph center (200,150) lands at viewport center.
        assert_eq!(cam.x, 1120.0 / 2.0 - 200.0 * 2.0);
        assert_eq!(cam.y, 920.0 / 2.0 - 150.0 * 2.0);
    }

    #[test]
    fn drawer_inset_centers_fit_in_uncovered_width() {
        // A 560px chat drawer leaves 560×920: zoom drops to 1× and the graph
        // center lands mid-uncovered-area, not mid-window.
        let cam = fit_camera_inset((0.0, 0.0, 400.0, 300.0), 1120.0, 920.0, 560.0).unwrap();
        assert_eq!(cam.zoom, 1.0);
        assert_eq!(cam.x, (1120.0 - 560.0) / 2.0 - 200.0);
        // Zero inset must reduce to the plain full-viewport fit.
        let full = fit_camera_inset((0.0, 0.0, 400.0, 300.0), 1120.0, 920.0, 0.0).unwrap();
        assert_eq!(full.zoom, 2.0);
        assert!(cam.x < full.x);
    }

    #[test]
    fn fit_camera_clamps_zoom_range() {
        // Single point pads to 160×160 → raw zoom 7.5 clamps to the 3× ceiling.
        let cam = fit_camera((0.0, 0.0, 0.0, 0.0), 1200.0, 1200.0).unwrap();
        assert_eq!(cam.zoom, 3.0);
        // Huge graph clamps to the 0.5× floor instead of vanishing.
        let cam = fit_camera((0.0, 0.0, 100_000.0, 100_000.0), 1200.0, 700.0).unwrap();
        assert_eq!(cam.zoom, 0.5);
    }

    #[test]
    fn fit_camera_rejects_unlaid_out_viewport() {
        // A 0×0 rect (hidden/unstyled canvas) must never produce a fit to latch.
        assert_eq!(fit_camera((0.0, 0.0, 100.0, 100.0), 0.0, 0.0), None);
        assert_eq!(fit_camera((0.0, 0.0, 100.0, 100.0), 0.0, 700.0), None);
        assert_eq!(fit_camera((0.0, 0.0, 100.0, 100.0), 1200.0, 0.0), None);
    }

    #[test]
    fn auto_fit_waits_for_authoritative_nonempty_layout() {
        assert!(!should_auto_fit(None, false, false, false));
        assert!(!should_auto_fit(None, true, true, false));
        assert!(should_auto_fit(None, true, false, false));
        assert!(should_auto_fit(None, true, false, true));
    }

    #[test]
    fn fallback_fit_refits_once_on_first_seeded_welcome() {
        // The latched fit ran on fallback positions; the Welcome restore may
        // sit outside that viewport, so it earns exactly one refit.
        assert!(should_auto_fit(Some(false), true, false, true));
        assert!(!should_auto_fit(Some(false), true, false, false));
    }

    #[test]
    fn seeded_fit_is_final() {
        assert!(!should_auto_fit(Some(true), true, false, true));
        assert!(!should_auto_fit(Some(true), true, false, false));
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
        // Real failures (both flows) surface as errors.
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
            assert!(
                matches!(github_error_toast(label), (ToastKind::Error, _)),
                "{label} should be Error"
            );
            // Check the friendly message, not fallback (same Error kind either way).
            let (_, msg) = github_error_toast(label);
            assert!(
                !msg.contains(label),
                "{label} fell through to the code-echoing fallback"
            );
        }
    }

    #[test]
    fn github_error_toast_unknown_code_falls_back_without_panicking() {
        let (kind, msg) = github_error_toast("some_unmapped_code");
        assert!(matches!(kind, ToastKind::Error));
        assert!(
            msg.contains("some_unmapped_code"),
            "fallback echoes the code"
        );
    }
}
