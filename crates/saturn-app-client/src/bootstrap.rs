//! Pure bootstrap/layout helpers pulled out of `App`: camera auto-fit, the
//! offline mock graph, and the GitHub OAuth error-code → toast mapping. None
//! touch context-provider scope — they operate on signals passed in by `App`.

use dioxus::prelude::*;
use std::collections::{HashMap, HashSet};

use crate::models::{
    AgentNode, AgentStatus, Edge, EdgeKey, GraphState, NodePositions, Position, ToastKind, UiState,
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

pub fn fit_to_viewport(positions: &Signal<NodePositions>, ui: &mut Signal<UiState>) {
    let p = positions.read();
    if p.positions.is_empty() {
        return;
    }

    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;

    for pos in p.positions.values() {
        min_x = min_x.min(pos.x);
        min_y = min_y.min(pos.y);
        max_x = max_x.max(pos.x);
        max_y = max_y.max(pos.y);
    }
    drop(p);

    let padding = 80.0;
    min_x -= padding;
    min_y -= padding;
    max_x += padding;
    max_y += padding;

    let graph_w = max_x - min_x;
    let graph_h = max_y - min_y;

    let (vw, vh) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| {
            let rect = el.get_bounding_client_rect();
            (rect.width(), rect.height())
        })
        .unwrap_or((1200.0, 700.0));

    let zoom = (vw / graph_w).min(vh / graph_h).clamp(0.5, 3.0);
    let cx = (min_x + max_x) / 2.0;
    let cy = (min_y + max_y) / 2.0;

    let mut ui_w = ui.write();
    ui_w.camera.zoom = zoom;
    ui_w.camera.x = vw / 2.0 - cx * zoom;
    ui_w.camera.y = vh / 2.0 - cy * zoom;
    // Programmatic move — sync parallax tracker to the new camera position
    // so the backdrop snaps into the right parallax offset for this view.
    ui_w.parallax_pan = (ui_w.camera.x, ui_w.camera.y);
    ui_w.camera_anim_id = None;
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
            // Mock graph is offline-only fallback (no Saturn, no viz-server),
            // so these positions ARE the canonical layout — render immediately.
            authoritative: true,
            // No viz-server means no Welcome ever lands; value is moot offline.
            seeded: false,
            display_ready: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::github_error_toast;
    use crate::models::ToastKind;

    #[test]
    fn github_error_toast_maps_install_and_manifest_labels() {
        // Cancel / already-done are informational, not errors.
        for label in ["install_denied", "provision_denied", "already_provisioned"] {
            assert!(
                matches!(github_error_toast(label), (ToastKind::Info, _)),
                "{label} should be Info"
            );
        }
        // Real failures (both flows) surface as errors. Covers every label the
        // runtime actually emits (saturn/src/api/auth_github.rs) that maps to a
        // non-fallback arm.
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
            // ...and must use its explicit friendly message, NOT the generic
            // fallback (which echoes the raw code). The fallback is also `Error`,
            // so the kind check alone can't catch a label silently dropped from
            // its arm — this assertion does.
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
