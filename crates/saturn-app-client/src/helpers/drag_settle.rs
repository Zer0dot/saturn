//! After a local drag ends, the force simulation continues pushing tethered
//! neighbors toward equilibrium. Only the dragged node's final position was
//! broadcast to viz-server — neighbors would snap back to their pre-drag
//! positions on refresh. This module diffs the current `NodePositions`
//! against a snapshot taken at drag-start and broadcasts `PositionUpdate`
//! for every node that moved past `SETTLE_EPSILON`.
//!
//! Fired from two places:
//! - `sim_loop` on sim settle (normal path).
//! - `canvas` via a 3-second safety timeout after drag-end (in case the sim
//!   never drops below the equilibrium threshold because the user is still
//!   interacting).
//!
//! Whichever fires first clears `pending_settle_broadcast`; the other is a no-op.

use dioxus::prelude::*;

use crate::models::{NodePositions, UiState};
use crate::net::ws;

/// Minimum world-unit delta for a node's position to be considered "moved"
/// and worth broadcasting. Filters sub-pixel jitter from force integration
/// while staying well below a node radius so meaningful shifts are caught.
const SETTLE_EPSILON: f64 = 1.0;

/// Atomic check-and-consume on `pending_settle_broadcast`. Returns the
/// snapshot to diff against, or `None` if another caller already ran.
fn take_snapshot(
    mut ui: Signal<UiState>,
) -> Option<std::collections::HashMap<String, (f64, f64)>> {
    let mut ui_w = ui.write();
    if !ui_w.pending_settle_broadcast {
        return None;
    }
    ui_w.pending_settle_broadcast = false;
    ui_w.drag_snapshot.take()
}

/// Diff current positions against the pre-drag snapshot and broadcast
/// `PositionUpdate` for every node whose total delta exceeds `SETTLE_EPSILON`.
pub fn broadcast_settle_diff(
    ui: Signal<UiState>,
    positions: Signal<NodePositions>,
    ws_socket: Signal<Option<web_sys::WebSocket>>,
) {
    let Some(snapshot) = take_snapshot(ui) else {
        return;
    };
    let pos_r = positions.read();
    for (id, (old_x, old_y)) in snapshot {
        let Some(p) = pos_r.positions.get(&id) else {
            continue;
        };
        let dx = (p.x - old_x).abs();
        let dy = (p.y - old_y).abs();
        if dx + dy < SETTLE_EPSILON {
            continue;
        }
        ws::send_message(
            &ws_socket,
            &ws::ClientMessage::PositionUpdate {
                node_id: id,
                x: p.x,
                y: p.y,
                pinned: p.pinned,
            },
        );
    }
}
