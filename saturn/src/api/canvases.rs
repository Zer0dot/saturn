//! Canvas registry API: the canvases on this host the caller may enter, and
//! creating a new one. Served by every canvas runtime from the shared store.

use super::auth::CurrentUser;
use super::{db_error, error_response, operator, AppState};
use crate::db;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, put};
use axum::Json;
use serde::Deserialize;

const MAX_CANVAS_NAME_CHARS: usize = 64;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/canvases", get(list_canvases).post(create_canvas))
        .route("/canvas/name", put(rename_canvas))
        .route("/canvas", delete(retire_canvas))
}

fn canvas_json(
    canvas: &db::Canvas,
    can_rename: bool,
    can_delete: bool,
    can_import_as_new: bool,
) -> serde_json::Value {
    serde_json::json!({
        "id": canvas.id,
        "name": canvas.name,
        "path": canvas.path(),
        "role": canvas.role,
        "can_rename": can_rename,
        "can_delete": can_delete,
        "can_import_as_new": can_import_as_new,
        "created_at": canvas.created_at,
    })
}

#[cfg(target_os = "linux")]
fn import_available(state: &AppState) -> bool {
    crate::backup::import_new::available(&state.config)
}

#[cfg(not(target_os = "linux"))]
fn import_available(_: &AppState) -> bool {
    false
}

async fn list_canvases(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
) -> Response {
    // A runtime with no user store has no registry and is its only canvas.
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => return Json(serde_json::json!([])).into_response(),
        Err(e) => return db_error(e),
    }
    let import_available = import_available(&state);
    match db::list_canvases_for(&state.pool, &user.id).await {
        Ok(canvases) => Json(
            canvases
                .iter()
                .map(|canvas| {
                    let current = canvas.id == state.config.paths.canvas_id;
                    let default = canvas.id == db::DEFAULT_CANVAS_ID;
                    let can_delete = current && !default && canvas.role.as_deref() == Some("owner");
                    let can_rename = can_delete
                        || (current
                            && default
                            && operator::can_rename_default(&state, &headers, &user.id));
                    canvas_json(canvas, can_rename, can_delete, current && import_available)
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
struct CanvasName {
    name: String,
}

async fn create_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CanvasName>,
) -> Response {
    let Some(name) = validated_name(&body.name) else {
        return invalid_name();
    };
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

pub(super) fn validated_name(raw: &str) -> Option<&str> {
    let name = raw.trim();
    (1..=MAX_CANVAS_NAME_CHARS)
        .contains(&name.chars().count())
        .then_some(name)
}

pub(super) fn invalid_name() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_name",
        "canvas name must be 1 to 64 characters",
    )
}

async fn rename_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
    Json(body): Json<CanvasName>,
) -> Response {
    let Some(name) = validated_name(&body.name) else {
        return invalid_name();
    };
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "canvases_unavailable",
                "this runtime has no canvas registry",
            )
        }
        Err(error) => return db_error(error),
    }
    let id = &state.config.paths.canvas_id;
    let can_rename_default =
        id == db::DEFAULT_CANVAS_ID && operator::can_rename_default(&state, &headers, &user.id);
    match db::rename_canvas(&state.pool, id, &user.id, name, can_rename_default).await {
        Ok(Some(canvas)) => Json(canvas_json(
            &canvas,
            true,
            id != db::DEFAULT_CANVAS_ID,
            import_available(&state),
        ))
        .into_response(),
        Ok(None) => error_response(
            StatusCode::FORBIDDEN,
            "canvas_rename_forbidden",
            "You do not have permission to rename this canvas",
        ),
        Err(error) => db_error(error),
    }
}

async fn retire_canvas(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    let forbidden = || {
        error_response(
            StatusCode::FORBIDDEN,
            "canvas_delete_forbidden",
            "Only an owner can delete this child canvas",
        )
    };
    let id = &state.config.paths.canvas_id;
    if id == db::DEFAULT_CANVAS_ID {
        return forbidden();
    }
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "canvases_unavailable",
                "this runtime has no canvas registry",
            )
        }
        Err(error) => return db_error(error),
    }
    match db::retire_canvas(&state.pool, id, &user.id).await {
        Ok(true) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"status": "retiring"})),
        )
            .into_response(),
        Ok(false) => forbidden(),
        Err(error) => db_error(error),
    }
}
