//! Authentication: login, session middleware, user endpoints.
//!
//! The identity carrier is a cargo feature: `hosted` (default) = signed
//! `__Host-saturn_session` + session rows + `[tenant]` binding/edge proof;
//! without it (selfhost) = a plain `saturn_user` id cookie. Identity alone
//! does not confer management authority; operator middleware gates both modes.

use super::{ApiError, AppState};
use crate::db::{self, User};
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::{Json, Router};
use std::str::FromStr;

#[cfg(feature = "hosted")]
mod hosted;
mod member;
#[cfg(not(feature = "hosted"))]
mod open;

#[cfg(feature = "hosted")]
pub(crate) use hosted::has_edge_proof;

#[cfg(feature = "hosted")]
pub use hosted::{authed_routes, public_routes, require_auth, require_edge_proof, session_user};
#[cfg(not(feature = "hosted"))]
pub use open::{authed_routes, public_routes, require_auth, session_user, OPEN_COOKIE_NAME};

pub use member::{not_canvas_member, require_member, MemberGate};

pub(crate) const MAX_DISPLAY_NAME_LEN: usize = 64;

fn login_name_error(error: sqlx::Error) -> ApiError {
    match error {
        sqlx::Error::Database(ref cause)
            if cause.is_unique_violation() && cause.message().contains("users.display_name") =>
        {
            ApiError::conflict("name_collision", "this display_name is no longer available")
        }
        other => other.into(),
    }
}

/// Pulls the `User` the auth middleware injected into request extensions.
/// `INTERNAL_SERVER_ERROR` here means the middleware wiring is broken.
pub struct CurrentUser(pub User);

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        parts
            .extensions
            .get::<User>()
            .cloned()
            .map(CurrentUser)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// Trim, length, and `system` sentinel gate shared by login and rename.
/// Case-insensitive on the sentinel; the DB lookup alone is case-sensitive.
fn validate_display_name(raw: &str) -> Result<&str, ApiError> {
    let trimmed = raw.trim();
    let invalid = |message: &str| Err(ApiError::bad_request("invalid_display_name", message));
    if trimmed.is_empty() {
        return invalid("display_name must not be empty");
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_LEN {
        return invalid("display_name must be at most 64 characters");
    }
    if trimmed.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return invalid("'system' is a reserved display_name");
    }
    Ok(trimmed)
}

/// Blank/absent timezone → `None`; anything else must be a valid IANA zone.
fn validate_timezone(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    chrono_tz::Tz::from_str(raw).map_err(|_| {
        ApiError::bad_request(
            "invalid_timezone",
            format!("'{raw}' is not a recognized IANA timezone (e.g. 'America/New_York')"),
        )
    })?;
    Ok(Some(raw.to_string()))
}

/// Routes identical in both modes; each mode adds its own `/logout`.
fn user_routes() -> Router<AppState> {
    // Management mutations require same-origin requests and non-GET methods.
    Router::new()
        .route("/me", get(me))
        .route("/me/display-name", put(set_my_display_name))
        .route("/me/timezone", put(set_my_timezone))
        .route("/users", get(list_users_handler))
}

#[derive(serde::Deserialize)]
struct SetDisplayNameRequest {
    display_name: String,
}

fn user_gone() -> ApiError {
    ApiError::not_found("user_not_found", "User no longer exists")
}

async fn set_my_display_name(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<SetDisplayNameRequest>,
) -> Result<Json<User>, ApiError> {
    let trimmed = validate_display_name(&body.display_name)?;
    // Case-insensitive against other users and live agents, as at login.
    db::check_user_name_available_except(&state.pool, trimmed, Some(&user.id))
        .await
        .map_err(|msg| ApiError::conflict("name_collision", msg))?;
    // The UNIQUE constraint catches a collision that raced the check above.
    match db::set_user_display_name(&state.pool, &user.id, trimmed).await {
        Ok(true) => {}
        Ok(false) => return Err(user_gone()),
        Err(sqlx::Error::Database(e)) if e.message().contains("users.display_name") => {
            return Err(ApiError::conflict(
                "name_collision",
                "another user already has this display_name",
            ))
        }
        Err(e) => return Err(e.into()),
    }
    let user = db::get_user(&state.pool, &user.id).await?;
    user.map(Json).ok_or_else(user_gone)
}

#[derive(serde::Deserialize)]
struct SetTimezoneRequest {
    timezone: Option<String>,
}

async fn set_my_timezone(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<SetTimezoneRequest>,
) -> Result<StatusCode, ApiError> {
    let normalized = validate_timezone(body.timezone.as_deref())?;
    if !db::set_user_timezone(&state.pool, &user.id, normalized.as_deref()).await? {
        return Err(user_gone());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn me(CurrentUser(user): CurrentUser) -> impl IntoResponse {
    ([("saturn-history-sync", "1")], Json(user))
}

async fn list_users_handler(State(state): State<AppState>) -> Result<Json<Vec<User>>, ApiError> {
    let mut users = db::list_users(&state.pool).await?;
    // A members-only canvas lists only its members, which keeps ask-user
    // targeting inside the canvas.
    if db::user_store::is_attached(&state.pool).await? {
        let canvas = &state.config.paths.canvas_id;
        if let Some(members) = db::canvas_member_ids(&state.pool, canvas).await? {
            users.retain(|user| members.contains(&user.id));
        }
    }
    Ok(Json(users))
}
