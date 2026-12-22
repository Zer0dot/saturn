//! Members and invites of the canvas this runtime serves.

use super::auth::CurrentUser;
use super::{ApiError, AppState};
use crate::db;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Json;
use serde::Deserialize;

/// Longest invite token the client will send.
const MAX_INVITE_TOKEN_BYTES: usize = 1024;

/// Member-gated routes.
pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/canvas/members", get(list_members))
        .route("/canvas/members/{user_id}", delete(remove_member))
        .route("/canvas/invites", post(create_invite))
        .route("/canvas/invites/{token_hash}", delete(revoke_invite))
}

/// Accepting an invite is how a non-member gets in, so it needs a login
/// but not membership.
pub fn accept_routes() -> axum::Router<AppState> {
    axum::Router::new().route("/canvas/invites/accept", post(accept_invite))
}

/// Whether the caller may use this canvas, for the supervisor to ask before
/// it proxies a WebSocket. A browser's handshake carries the login but not
/// the operator grant, so this is gated on login and membership alone.
pub fn access_routes() -> axum::Router<AppState> {
    axum::Router::new().route("/canvas/access", get(|| async { StatusCode::NO_CONTENT }))
}

/// The registry lives in the user store; a runtime without one has no
/// members or invites.
async fn require_store(state: &AppState) -> Result<(), ApiError> {
    if !db::user_store::is_attached(&state.pool).await? {
        return Err(ApiError::not_found(
            "canvases_unavailable",
            "this runtime has no user store to register canvases in",
        ));
    }
    Ok(())
}

async fn require_owner(state: &AppState, user_id: &str) -> Result<(), ApiError> {
    let canvas_id = &state.config.paths.canvas_id;
    if !db::may_remove_members(&state.pool, canvas_id, user_id).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_canvas_owner",
            "only an owner of this canvas may do this",
        ));
    }
    Ok(())
}

/// One answer for every way an invite can be unusable, so a caller learns
/// nothing about tokens that exist.
fn invalid_invite() -> ApiError {
    ApiError::not_found("invalid_invite", "this invite is not valid")
}

async fn list_members(
    State(state): State<AppState>,
) -> Result<Json<Vec<db::CanvasMember>>, ApiError> {
    require_store(&state).await?;
    let members = db::list_canvas_members(&state.pool, &state.config.paths.canvas_id).await?;
    Ok(Json(members))
}

async fn remove_member(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(user_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_store(&state).await?;
    require_owner(&state, &user.id).await?;
    let canvas_id = &state.config.paths.canvas_id;
    match db::remove_canvas_member(&state.pool, canvas_id, &user_id).await? {
        db::RemoveMember::Removed => Ok(StatusCode::NO_CONTENT),
        db::RemoveMember::NotMember => Err(ApiError::not_found(
            "member_not_found",
            "no such member of this canvas",
        )),
        db::RemoveMember::LastOwner => Err(ApiError::conflict(
            "last_owner",
            "a canvas must keep at least one owner",
        )),
    }
}

async fn create_invite(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> Result<Response, ApiError> {
    require_store(&state).await?;
    let canvas_id = &state.config.paths.canvas_id;
    if !db::may_invite(&state.pool, canvas_id, &user.id).await? {
        return Ok(super::auth::not_canvas_member());
    }
    let invite = db::create_canvas_invite(&state.pool, canvas_id, &user.id)
        .await?
        .ok_or_else(invalid_invite)?;
    let body = serde_json::json!({
        "token": invite.token,
        "token_hash": invite.token_hash,
        "path": format!("{}/#/invite/{}", state.config.api.path_prefix, invite.token),
        "expires_at": invite.expires_at,
    });
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

async fn revoke_invite(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(token_hash): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_store(&state).await?;
    require_owner(&state, &user.id).await?;
    let canvas_id = &state.config.paths.canvas_id;
    if !db::revoke_canvas_invite(&state.pool, canvas_id, &token_hash).await? {
        return Err(invalid_invite());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct AcceptInvite {
    token: String,
}

async fn accept_invite(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<AcceptInvite>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if body.token.is_empty() || body.token.len() > MAX_INVITE_TOKEN_BYTES {
        return Err(invalid_invite());
    }
    if !db::user_store::is_attached(&state.pool).await? {
        return Err(invalid_invite());
    }
    let canvas_id = &state.config.paths.canvas_id;
    if !db::accept_canvas_invite(&state.pool, canvas_id, &body.token, &user.id).await? {
        return Err(invalid_invite());
    }
    Ok(Json(
        serde_json::json!({ "ok": true, "canvas_id": canvas_id }),
    ))
}
