//! Operator dispatcher pause/resume; in-memory, so a restart resumes.
//! Pause skips the tick body; in-flight turns still run to completion.

use super::AppState;
use crate::events::{self, SystemEvent};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/dispatcher/pause", post(pause_handler))
        .route("/dispatcher/resume", post(resume_handler))
        .route("/dispatcher/status", get(status_handler))
}

async fn pause_handler(State(state): State<AppState>) -> Json<Value> {
    set_paused(&state, true)
}

async fn resume_handler(State(state): State<AppState>) -> Json<Value> {
    set_paused(&state, false)
}

/// Idempotent: only a real transition emits an SSE event.
fn set_paused(state: &AppState, paused: bool) -> Json<Value> {
    let mut ctrl = state.dispatcher_control.lock().unwrap();
    let changed = ctrl.paused != paused;
    if changed {
        ctrl.paused = paused;
        ctrl.paused_since = paused.then(|| chrono::Utc::now().timestamp());
    }
    let paused_since = ctrl.paused_since;
    drop(ctrl);

    if changed {
        let event = match paused_since {
            Some(paused_since) => SystemEvent::DispatcherPaused { paused_since },
            None => SystemEvent::DispatcherResumed {},
        };
        events::emit(&state.events, event);
        tracing::info!("Dispatcher {}", if paused { "paused" } else { "resumed" });
    }
    if paused {
        Json(json!({ "paused": true, "paused_since": paused_since }))
    } else {
        Json(json!({ "paused": false }))
    }
}

async fn status_handler(State(state): State<AppState>) -> Json<Value> {
    let ctrl = state.dispatcher_control.lock().unwrap();
    Json(json!({ "paused": ctrl.paused, "paused_since": ctrl.paused_since }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_real_transitions_emit_and_resume_body_is_exact() {
        let state = crate::api::demos::app_state().await;
        let mut rx = state.events.subscribe();
        let Json(paused) = set_paused(&state, true);
        let since = paused["paused_since"].as_i64().unwrap();
        assert_eq!(paused, json!({"paused": true, "paused_since": since}));
        assert_eq!(set_paused(&state, true).0, paused);
        for _ in 0..2 {
            assert_eq!(set_paused(&state, false).0, json!({"paused": false}));
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemEvent::DispatcherPaused { paused_since }) if paused_since == since
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemEvent::DispatcherResumed {})
        ));
        assert!(rx.try_recv().is_err());
    }
}
