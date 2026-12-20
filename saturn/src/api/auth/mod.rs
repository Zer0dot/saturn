//! Authentication: login, session middleware, user endpoints.
//!
//! The identity carrier is a cargo feature: `hosted` (default) = signed
//! `__Host-saturn_session` + session rows + `[tenant]` binding/edge proof;
//! without it (selfhost) = a plain `saturn_user` id cookie. Identity alone
//! does not confer management authority; operator middleware gates both modes.

use super::{db_error, error_response, AppState};
use crate::db::{self, User};
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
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

fn login_name_error(error: sqlx::Error) -> Response {
    match error {
        sqlx::Error::Database(ref cause)
            if cause.is_unique_violation() && cause.message().contains("users.display_name") =>
        {
            error_response(
                StatusCode::CONFLICT,
                "name_collision",
                "this display_name is no longer available",
            )
        }
        other => db_error(other),
    }
}

/// Validates an IANA timezone string (empty = None); normalized or error.
fn parse_iana_timezone(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    chrono_tz::Tz::from_str(trimmed)
        .map(|_| trimmed.to_string())
        .map_err(|_| {
            format!(
                "'{}' is not a recognized IANA timezone (e.g. 'America/New_York')",
                trimmed
            )
        })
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
#[allow(clippy::result_large_err)]
fn validate_display_name(raw: &str) -> Result<&str, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must not be empty",
        ));
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_LEN {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must be at most 64 characters",
        ));
    }
    if trimmed.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "'system' is a reserved display_name",
        ));
    }
    Ok(trimmed)
}

/// Blank/absent timezone → `None`; anything else must be a valid IANA zone.
#[allow(clippy::result_large_err)]
fn validate_timezone(raw: Option<&str>) -> Result<Option<String>, Response> {
    match raw.filter(|s| !s.trim().is_empty()) {
        Some(raw) => parse_iana_timezone(raw)
            .map(Some)
            .map_err(|msg| error_response(StatusCode::BAD_REQUEST, "invalid_timezone", &msg)),
        None => Ok(None),
    }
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

async fn set_my_display_name(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<SetDisplayNameRequest>,
) -> Response {
    let trimmed = match validate_display_name(&body.display_name) {
        Ok(name) => name,
        Err(resp) => return resp,
    };
    // Cross-namespace agent-vs-user check (same guard as POST /login).
    if let Err(msg) =
        db::check_user_name_available_except(&state.pool, trimmed, Some(&user.id)).await
    {
        return error_response(StatusCode::CONFLICT, "name_collision", &msg);
    }
    // Cheap pre-check; the UPDATE below catches the same collision under a
    // TOCTOU race via the UNIQUE constraint error.
    match db::get_user_by_name(&state.pool, trimmed).await {
        Ok(Some(existing)) if existing.id != user.id => {
            return error_response(
                StatusCode::CONFLICT,
                "name_collision",
                "another user already has this display_name",
            );
        }
        Ok(_) => {}
        Err(e) => return db_error(e),
    }

    match db::set_user_display_name(&state.pool, &user.id, trimmed).await {
        Ok(true) => match db::get_user(&state.pool, &user.id).await {
            Ok(Some(u)) => Json(u).into_response(),
            Ok(None) => error_response(
                StatusCode::NOT_FOUND,
                "user_not_found",
                "User no longer exists",
            ),
            Err(e) => db_error(e),
        },
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "user_not_found",
            "User no longer exists",
        ),
        Err(sqlx::Error::Database(e)) if e.message().contains("users.display_name") => {
            error_response(
                StatusCode::CONFLICT,
                "name_collision",
                "another user already has this display_name",
            )
        }
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
struct SetTimezoneRequest {
    timezone: Option<String>,
}

async fn set_my_timezone(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<SetTimezoneRequest>,
) -> Response {
    let normalized = match validate_timezone(body.timezone.as_deref()) {
        Ok(tz) => tz,
        Err(resp) => return resp,
    };

    match db::set_user_timezone(&state.pool, &user.id, normalized.as_deref()).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "user_not_found",
            "User no longer exists",
        ),
        Err(e) => db_error(e),
    }
}

async fn me(CurrentUser(user): CurrentUser) -> impl IntoResponse {
    ([("saturn-history-sync", "1")], Json(user))
}

async fn list_users_handler(State(state): State<AppState>) -> Response {
    let mut users = match db::list_users(&state.pool).await {
        Ok(users) => users,
        Err(e) => return db_error(e),
    };
    // A members-only canvas shows only its members, which also keeps
    // ask-user targeting inside the canvas.
    match db::user_store::is_attached(&state.pool).await {
        Ok(true) => match db::canvas_member_ids(&state.pool, &state.config.paths.canvas_id).await {
            Ok(Some(members)) => users.retain(|user| members.contains(&user.id)),
            Ok(None) => {}
            Err(e) => return db_error(e),
        },
        Ok(false) => {}
        Err(e) => return db_error(e),
    }
    Json(users).into_response()
}
