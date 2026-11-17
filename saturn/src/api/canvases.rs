//! Canvas registry API: the canvases on this host the caller may enter, and
//! creating a new one. Served by every canvas runtime from the shared store.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::db;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use serde::Deserialize;

const MAX_CANVAS_NAME_CHARS: usize = 64;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/canvases", get(list_canvases).post(create_canvas))
}

fn canvas_json(canvas: &db::Canvas) -> serde_json::Value {
    serde_json::json!({
        "id": canvas.id,
        "name": canvas.name,
        "path": canvas.path(),
        "role": canvas.role,
        "created_at": canvas.created_at,
    })
}

async fn list_canvases(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    // A runtime with no user store has no registry and is its only canvas.
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => return Json(serde_json::json!([])).into_response(),
        Err(e) => return db_error(e),
    }
    match db::list_canvases_for(&state.pool, &user.id).await {
        Ok(canvases) => Json(canvases.iter().map(canvas_json).collect::<Vec<_>>()).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
struct CreateCanvas {
    name: String,
}

async fn create_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CreateCanvas>,
) -> Response {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_CANVAS_NAME_CHARS {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "canvas name must be 1 to 64 characters",
        );
    }
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "canvases_unavailable",
                "this runtime has no user store to register canvases in",
            )
        }
        Err(e) => return db_error(e),
    }
    match db::may_create_canvas(&state.pool, &user.id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::FORBIDDEN,
                "not_canvas_member",
                "only a member of a canvas on this host may create one",
            )
        }
        Err(e) => return db_error(e),
    }
    match db::create_canvas(&state.pool, name, &user.id).await {
        Ok(canvas) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "id": canvas.id,
                "name": canvas.name,
                "path": canvas.path(),
            })),
        )
            .into_response(),
        Err(db::CreateCanvasError::Limit) => error_response(
            StatusCode::CONFLICT,
            "canvas_limit",
            "this host already has the maximum number of canvases",
        ),
        Err(db::CreateCanvasError::Sqlx(e)) => db_error(e),
    }
}
