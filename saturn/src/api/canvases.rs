//! Canvas registry API: the canvases on this host the caller may enter, and
//! creating a new one. Served by every canvas runtime from the shared store.

use super::auth::CurrentUser;
use super::{operator, ApiError, AppState};
use crate::db;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, put};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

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
) -> Value {
    json!({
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

/// 404 `canvases_unavailable` (`message`) on a runtime without a user store.
pub(super) async fn require_registry(state: &AppState, message: &str) -> Result<(), ApiError> {
    if !db::user_store::is_attached(&state.pool).await? {
        return Err(ApiError::not_found("canvases_unavailable", message));
    }
    Ok(())
}

async fn list_canvases(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    // A runtime with no user store has no registry and is its only canvas.
    if !db::user_store::is_attached(&state.pool).await? {
        return Ok(Json(json!([])));
    }
    let import_available = import_available(&state);
    let canvases = db::list_canvases_for(&state.pool, &user.id).await?;
    let mut out = Vec::with_capacity(canvases.len());
    for canvas in &canvases {
        let current = canvas.id == state.config.paths.canvas_id;
        let default = canvas.id == db::DEFAULT_CANVAS_ID;
        let can_delete = current && !default && canvas.role.as_deref() == Some("owner");
        let can_rename = can_delete
            || (current && default && operator::can_rename_default(&state, &headers, &user.id));
        out.push(canvas_json(
            canvas,
            can_rename,
            can_delete,
            current && import_available,
        ));
    }
    Ok(Json(Value::Array(out)))
}

#[derive(Deserialize)]
struct CanvasName {
    name: String,
}

async fn create_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<CanvasName>,
) -> Result<impl IntoResponse, ApiError> {
    let name = validated_name(&body.name).ok_or_else(invalid_name)?;
    require_registry(
        &state,
        "this runtime has no user store to register canvases in",
    )
    .await?;
    if !db::may_create_canvas(&state.pool, &user.id).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_canvas_member",
            "only a member of a canvas on this host may create one",
        ));
    }
    match db::create_canvas(&state.pool, name, &user.id).await {
        Ok(canvas) => Ok((
            StatusCode::CREATED,
            Json(json!({
                "id": canvas.id,
                "name": canvas.name,
                "path": canvas.path(),
            })),
        )),
        Err(db::CreateCanvasError::Limit) => Err(ApiError::conflict(
            "canvas_limit",
            "this host already has the maximum number of canvases",
        )),
        Err(db::CreateCanvasError::Sqlx(e)) => Err(e.into()),
    }
}

pub(super) fn validated_name(raw: &str) -> Option<&str> {
    let name = raw.trim();
    (1..=MAX_CANVAS_NAME_CHARS)
        .contains(&name.chars().count())
        .then_some(name)
}

pub(super) fn invalid_name() -> ApiError {
    ApiError::bad_request("invalid_name", "canvas name must be 1 to 64 characters")
}

async fn rename_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    headers: HeaderMap,
    Json(body): Json<CanvasName>,
) -> Result<Json<Value>, ApiError> {
    let name = validated_name(&body.name).ok_or_else(invalid_name)?;
    require_registry(&state, "this runtime has no canvas registry").await?;
    let id = &state.config.paths.canvas_id;
    let can_rename_default =
        id == db::DEFAULT_CANVAS_ID && operator::can_rename_default(&state, &headers, &user.id);
    let canvas = db::rename_canvas(&state.pool, id, &user.id, name, can_rename_default)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "canvas_rename_forbidden",
                "You do not have permission to rename this canvas",
            )
        })?;
    Ok(Json(canvas_json(
        &canvas,
        true,
        id != db::DEFAULT_CANVAS_ID,
        import_available(&state),
    )))
}

async fn retire_canvas(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<impl IntoResponse, ApiError> {
    let forbidden = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "canvas_delete_forbidden",
            "Only an owner can delete this child canvas",
        )
    };
    let id = &state.config.paths.canvas_id;
    if id == db::DEFAULT_CANVAS_ID {
        return Err(forbidden());
    }
    require_registry(&state, "this runtime has no canvas registry").await?;
    if !db::retire_canvas(&state.pool, id, &user.id).await? {
        return Err(forbidden());
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "retiring"}))))
}
