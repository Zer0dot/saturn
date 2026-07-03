//! Operator-controlled dispatcher pause/resume + status.
//!
//! Paused: per-tick body (scheduler/watcher tick, auto-terminate, callback
//! pings, dispatch) is skipped; in-flight agent tasks still run to completion.
//! Flag is shared `Arc<Mutex<DispatcherControl>>` between `AppState` (HTTP)
//! and `DispatcherDeps` (loop); in-memory only, resets unpaused on restart.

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

/// Flip pause to true; idempotent (repeat call returns 200, no duplicate SSE).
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

/// Flip pause to false; idempotent (repeat call returns 200, no duplicate SSE).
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

/// Current dispatcher control state (paused flag + since-timestamp).
async fn status_handler(State(state): State<AppState>) -> Response {
    let ctrl = state.dispatcher_control.lock().unwrap();
    let body = serde_json::json!({
        "paused": ctrl.paused,
        "paused_since": ctrl.paused_since,
    });
    Json(body).into_response()
}
