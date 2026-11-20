//! Members and invites of the canvas this runtime serves.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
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
#[allow(clippy::result_large_err)]
async fn require_store(state: &AppState) -> Result<(), Response> {
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(error_response(
            StatusCode::NOT_FOUND,
            "canvases_unavailable",
            "this runtime has no user store to register canvases in",
        )),
        Err(e) => Err(db_error(e)),
    }
}

fn owner_only() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        "not_canvas_owner",
        "only an owner of this canvas may do this",
    )
}

async fn list_members(State(state): State<AppState>) -> Response {
    if let Err(response) = require_store(&state).await {
        return response;
    }
    match db::list_canvas_members(&state.pool, &state.config.paths.canvas_id).await {
        Ok(members) => Json(members).into_response(),
        Err(e) => db_error(e),
    }
}

async fn remove_member(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(user_id): Path<String>,
) -> Response {
    if let Err(response) = require_store(&state).await {
        return response;
    }
    let canvas_id = &state.config.paths.canvas_id;
    match db::may_remove_members(&state.pool, canvas_id, &user.id).await {
        Ok(true) => {}
        Ok(false) => return owner_only(),
        Err(e) => return db_error(e),
    }
    match db::remove_canvas_member(&state.pool, canvas_id, &user_id).await {
        Ok(db::RemoveMember::Removed) => StatusCode::NO_CONTENT.into_response(),
        Ok(db::RemoveMember::NotMember) => error_response(
            StatusCode::NOT_FOUND,
            "member_not_found",
            "no such member of this canvas",
        ),
        Ok(db::RemoveMember::LastOwner) => error_response(
            StatusCode::CONFLICT,
            "last_owner",
            "a canvas must keep at least one owner",
        ),
        Err(e) => db_error(e),
    }
}

async fn create_invite(State(state): State<AppState>, CurrentUser(user): CurrentUser) -> Response {
    if let Err(response) = require_store(&state).await {
        return response;
    }
    let canvas_id = &state.config.paths.canvas_id;
    match db::may_invite(&state.pool, canvas_id, &user.id).await {
        Ok(true) => {}
        Ok(false) => return super::auth::not_canvas_member(),
        Err(e) => return db_error(e),
    }
    match db::create_canvas_invite(&state.pool, canvas_id, &user.id).await {
        Ok(Some(invite)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "token": invite.token,
                "token_hash": invite.token_hash,
                "path": format!("{}/#/invite/{}", state.config.api.path_prefix, invite.token),
                "expires_at": invite.expires_at,
            })),
        )
            .into_response(),
        Ok(None) => invalid_invite(),
        Err(e) => db_error(e),
    }
}

async fn revoke_invite(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path(token_hash): Path<String>,
) -> Response {
    if let Err(response) = require_store(&state).await {
        return response;
    }
    let canvas_id = &state.config.paths.canvas_id;
    match db::may_remove_members(&state.pool, canvas_id, &user.id).await {
        Ok(true) => {}
        Ok(false) => return owner_only(),
        Err(e) => return db_error(e),
    }
    match db::revoke_canvas_invite(&state.pool, canvas_id, &token_hash).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => invalid_invite(),
        Err(e) => db_error(e),
    }
}

/// One answer for every way an invite can be unusable, so a caller learns
/// nothing about tokens that exist.
fn invalid_invite() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "invalid_invite",
        "this invite is not valid",
    )
}

#[derive(Deserialize)]
struct AcceptInvite {
    token: String,
}

async fn accept_invite(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<AcceptInvite>,
) -> Response {
    if body.token.is_empty() || body.token.len() > MAX_INVITE_TOKEN_BYTES {
        return invalid_invite();
    }
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => {}
        Ok(false) => return invalid_invite(),
        Err(e) => return db_error(e),
    }
    let canvas_id = &state.config.paths.canvas_id;
    match db::accept_canvas_invite(&state.pool, canvas_id, &body.token, &user.id).await {
        Ok(true) => Json(serde_json::json!({ "ok": true, "canvas_id": canvas_id })).into_response(),
        Ok(false) => invalid_invite(),
        Err(e) => db_error(e),
    }
}
