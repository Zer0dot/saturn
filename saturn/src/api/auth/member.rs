//! Canvas membership gate: a members-only canvas serves only its members.

use crate::api::{ApiError, AppState};
use crate::db::{self, User};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use tokio::sync::OnceCell;

/// State of [`require_member`]. Whether the pool has a user store is fixed
/// when the pool is built, so it is looked up once.
#[derive(Clone)]
pub struct MemberGate {
    state: AppState,
    attached: Arc<OnceCell<bool>>,
}

impl MemberGate {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            attached: Arc::new(OnceCell::new()),
        }
    }
}

/// 403 whose `error` the client matches on.
pub fn not_canvas_member() -> Response {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "not_canvas_member",
        "not_canvas_member",
    )
    .into_response()
}

/// Runs inside `require_auth`. A runtime without a user store, and a canvas
/// the registry does not know, have no membership to enforce.
pub async fn require_member(State(gate): State<MemberGate>, req: Request, next: Next) -> Response {
    let pool = &gate.state.pool;
    let attached = gate
        .attached
        .get_or_try_init(|| db::user_store::is_attached(pool))
        .await;
    match attached {
        Ok(true) => {}
        Ok(false) => return next.run(req).await,
        Err(e) => return ApiError::from(e).into_response(),
    }
    let Some(user) = req.extensions().get::<User>() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match db::may_use_canvas(pool, &gate.state.config.paths.canvas_id, &user.id).await {
        Ok(true) => next.run(req).await,
        Ok(false) => not_canvas_member(),
        Err(e) => ApiError::from(e).into_response(),
    }
}
