//! Operator-controlled dispatcher pause/resume + status.
//!
//! When paused, the dispatcher's per-tick body (scheduler tick, watcher tick,
//! auto-terminate, callback pings, `find_ready_agents` dispatch) is fully
//! skipped — currently executing agent tasks run to their natural end but no
//! new work is picked up. The pause flag is shared via
//! `Arc<Mutex<DispatcherControl>>` between `AppState` (where HTTP handlers
//! mutate it) and `DispatcherDeps` (where the loop reads it). In-memory only;
//! restart implies unpaused.

use super::AppState;
use crate::events::{self, SystemEvent};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/dispatcher/pause", post(pause_handler))
        .route("/dispatcher/resume", post(resume_handler))
        .route("/dispatcher/status", get(status_handler))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Flip the pause flag to `true`. Idempotent: a second call returns 200 with
/// the existing `paused_since` and does NOT emit a duplicate SSE event.
async fn pause_handler(State(state): State<AppState>) -> Response {
    let mut ctrl = state.dispatcher_control.lock().unwrap();
    let already_paused = ctrl.paused;
    if !already_paused {
        ctrl.paused = true;
        ctrl.paused_since = Some(now());
    }
    let paused_since = ctrl.paused_since;
    drop(ctrl);

    if !already_paused {
        events::emit(
            &state.events,
            SystemEvent::DispatcherPaused {
                // Always Some at this point — we just set it under the lock.
                paused_since: paused_since.expect("paused_since set under lock above"),
            },
        );
        tracing::info!("Dispatcher paused");
    }

    Json(serde_json::json!({
        "paused": true,
        "paused_since": paused_since,
    }))
    .into_response()
}

/// Flip the pause flag to `false`. Idempotent: a second call returns 200 and
/// does NOT emit a duplicate SSE event.
async fn resume_handler(State(state): State<AppState>) -> Response {
    let mut ctrl = state.dispatcher_control.lock().unwrap();
    let was_paused = ctrl.paused;
    if was_paused {
        ctrl.paused = false;
        ctrl.paused_since = None;
    }
    drop(ctrl);

    if was_paused {
        events::emit(&state.events, SystemEvent::DispatcherResumed {});
        tracing::info!("Dispatcher resumed");
    }

    Json(serde_json::json!({
        "paused": false,
    }))
    .into_response()
}

/// Current dispatcher control state. Useful for visualizer banner ("paused
/// 47s ago") and for tests confirming pause/resume idempotency.
async fn status_handler(State(state): State<AppState>) -> Response {
    let ctrl = state.dispatcher_control.lock().unwrap();
    let body = serde_json::json!({
        "paused": ctrl.paused,
        "paused_since": ctrl.paused_since,
    });
    Json(body).into_response()
}
