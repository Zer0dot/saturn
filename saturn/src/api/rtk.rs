use super::{ApiError, AppState};
use crate::db;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

pub fn routes() -> Router<AppState> {
    Router::new().route("/canvas/rtk-savings", get(savings))
}

async fn savings(State(state): State<AppState>) -> Response {
    match db::get_canvas_rtk_savings(&state.pool).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            tracing::warn!(%error, "Could not read canvas RTK estimates");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "savings_unavailable",
                "Output reduction estimates are unavailable",
            )
            .into_response()
        }
    }
}
