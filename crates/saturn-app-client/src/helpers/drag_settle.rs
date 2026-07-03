//! Diffs `NodePositions` against a drag-start snapshot and broadcasts
//! `PositionUpdate` for nodes moved past `SETTLE_EPSILON` — settling
//! neighbors have no broadcast of their own, else they'd snap back on
//! refresh. Fired from `sim_loop` on settle or a 3s safety timeout in
//! `canvas`; whichever runs first clears `pending_settle_broadcast`, the
//! other is a no-op.

use dioxus::prelude::*;

use crate::models::{NodePositions, UiState};
use crate::net::ws;

/// Min world-unit delta for "moved"; filters jitter below node radius.
const SETTLE_EPSILON: f64 = 1.0;

/// Atomically consumes `pending_settle_broadcast`; returns snapshot or None.
fn take_snapshot(mut ui: Signal<UiState>) -> Option<std::collections::HashMap<String, (f64, f64)>> {
    let mut ui_w = ui.write();
    if !ui_w.pending_settle_broadcast {
        return None;
    }
    ui_w.pending_settle_broadcast = false;
    ui_w.drag_snapshot.take()
}

/// Broadcasts `PositionUpdate` for nodes past `SETTLE_EPSILON` since drag-start.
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
