//! Diffs `NodePositions` against a drag-start snapshot and broadcasts
//! `PositionUpdate` for nodes moved past `SETTLE_EPSILON` — settling
//! neighbors have no broadcast of their own, else they'd snap back on
//! refresh. Fired from `sim_loop` on settle or a 3s safety timeout in
//! `canvas`; whichever runs first clears `pending_settle_broadcast`, the
//! other is a no-op.

use std::collections::HashMap;

use dioxus::prelude::*;

use crate::models::{NodePositions, UiState};
use crate::net::ws;

/// Min world-unit delta for "moved"; filters jitter below node radius.
const SETTLE_EPSILON: f64 = 1.0;

/// Consumes the pending settle snapshot; peeks first so an idle settle
/// doesn't notify UiState.
fn take_snapshot(mut ui: Signal<UiState>) -> Option<HashMap<String, (f64, f64)>> {
    if !ui.peek().pending_settle_broadcast {
        return None;
    }
    let mut ui = ui.write();
    ui.pending_settle_broadcast = false;
    ui.drag_snapshot.take()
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
        ws::send_position_update(&ws_socket, id, p.x, p.y, p.pinned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::Cell;

    thread_local! {
        static UI: Cell<Option<Signal<UiState>>> = const { Cell::new(None) };
        static RENDERS: Cell<u32> = const { Cell::new(0) };
    }

    #[component]
    fn Root() -> Element {
        let ui = use_signal(UiState::default);
        let _ = ui.read();
        UI.with(|s| s.set(Some(ui)));
        RENDERS.with(|r| r.set(r.get() + 1));
        rsx! { div {} }
    }

    #[test]
    fn snapshot_is_consumed_once_and_idle_settles_do_not_rerender() {
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        let ui = UI.with(|s| s.get()).expect("root rendered");

        assert_eq!(dom.in_runtime(|| take_snapshot(ui)), None);
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(RENDERS.with(|r| r.get()), 1);

        let snapshot = HashMap::from([("a1".to_string(), (1.0, 2.0))]);
        dom.in_runtime(|| {
            let mut ui = ui;
            let mut state = ui.write();
            state.pending_settle_broadcast = true;
            state.drag_snapshot = Some(snapshot.clone());
        });
        assert_eq!(dom.in_runtime(|| take_snapshot(ui)), Some(snapshot));
        assert!(!dom.in_runtime(|| ui.peek().pending_settle_broadcast));
        assert_eq!(dom.in_runtime(|| take_snapshot(ui)), None);
    }
}
