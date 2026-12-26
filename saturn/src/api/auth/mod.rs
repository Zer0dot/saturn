//! Authentication: name login, the identity cookie, user endpoints.
//!
//! Identity is a plain `saturn_user=<user id>` cookie, unsigned and without
//! `Secure`, so it survives plain-HTTP origins on a VPN or LAN. It is only a
//! name tag; operator middleware separately verifies human authority before
//! granting access to runtime management.

use super::{ApiError, AppState};
use crate::db::{self, User};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use std::str::FromStr;

mod member;

pub use member::{not_canvas_member, require_member, MemberGate};

/// Identity cookie name; MUST stay byte-identical to the viz-server's
/// `IDENTITY_COOKIE` (separate crate). No `__Host-`: that prefix demands
/// `Secure`, which plain-HTTP non-localhost origins can never satisfy.
pub const IDENTITY_COOKIE: &str = "saturn_user";

/// 400 days — the longest lifetime browsers honor.
const COOKIE_MAX_AGE_SECS: i64 = 400 * 24 * 60 * 60;

pub(crate) const MAX_DISPLAY_NAME_LEN: usize = 64;

/// The `system` row is seeded on every boot and owns BYOK keys; a forged
/// cookie must never resolve to it.
fn is_reserved_identity(id: &str) -> bool {
    id.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID)
}

/// The identity cookie value, or `None` when absent or sent more than once: a
/// second copy could be a planted `Domain` cookie shadowing the real one.
fn single_identity(headers: &HeaderMap) -> Option<String> {
    let mut found = headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| name.trim() == IDENTITY_COOKIE)
        .map(|(_, value)| value.trim().to_string());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Gates authed routes: the cookie's id must name an existing user.
pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    match authenticate(&state, req.headers()).await {
        Ok(user) => {
            req.extensions_mut().insert(user);
            next.run(req).await
        }
        Err(error) => error.into_response(),
    }
}

async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<User, ApiError> {
    let unauthorized =
        |message: &str| ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", message);
    let id = single_identity(headers).ok_or_else(|| unauthorized("Not logged in"))?;
    if is_reserved_identity(&id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "'system' is a reserved identity",
        ));
    }
    db::get_user(&state.pool, &id)
        .await?
        .ok_or_else(|| unauthorized("Unknown user; log in again"))
}

/// Identity lookup for public routes that redirect instead of 401ing (the
/// GitHub callbacks); `Ok(None)` for a missing cookie, reserved or unknown id.
pub async fn session_user(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<User>, sqlx::Error> {
    match single_identity(headers) {
        Some(id) if !is_reserved_identity(&id) => db::get_user(&state.pool, &id).await,
        _ => Ok(None),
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

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/login", post(login))
}

/// Management mutations require same-origin requests and non-GET methods.
pub fn authed_routes() -> Router<AppState> {
    Router::new()
        .route("/me", get(me))
        .route("/me/display-name", put(set_my_display_name))
        .route("/me/timezone", put(set_my_timezone))
        .route("/users", get(list_users_handler))
        .route("/logout", post(logout))
}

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

#[derive(serde::Deserialize)]
struct LoginRequest {
    display_name: String,
    #[serde(default)]
    timezone: Option<String>,
    /// Confirms logging in as an already-existing name instead of 409ing.
    #[serde(default)]
    existing: bool,
}

/// 409 carrying the stored name: the client confirms and re-posts exactly it.
fn name_exists(stored: &str) -> Response {
    let body = serde_json::json!({
        "error": format!("a user named '{stored}' already exists"),
        "code": "name_exists",
        "name": stored,
    });
    (StatusCode::CONFLICT, Json(body)).into_response()
}

/// A free name is created; a taken one is `409 name_exists` until the client
/// re-posts with `existing: true` — the name form's "log in as X?" confirm.
async fn login(
    State(state): State<AppState>,
    jar: CookieJar,
    Json(body): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let trimmed = validate_display_name(&body.display_name)?;
    let validated_tz = validate_timezone(body.timezone.as_deref())?;

    let mut user = match db::get_user_by_name(&state.pool, trimmed).await? {
        Some(u) if body.existing => u,
        Some(u) => return Ok(name_exists(&u.display_name)),
        None => {
            if let Some(stored) = db::find_user_display_name_nocase(&state.pool, trimmed).await? {
                return Ok(name_exists(&stored));
            }
            db::check_user_name_available(&state.pool, trimmed)
                .await
                .map_err(|msg| ApiError::conflict("name_collision", msg))?;
            db::create_or_get_user_by_name(&state.pool, trimmed)
                .await
                .map_err(login_name_error)?
        }
    };
    if let Some(tz) = validated_tz {
        db::set_user_timezone(&state.pool, &user.id, Some(&tz)).await?;
        user.timezone = Some(tz);
    }

    let cookie = Cookie::build((IDENTITY_COOKIE, user.id.clone()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECS))
        .build();
    Ok((jar.add(cookie), Json(user)).into_response())
}

/// Clears the browser cookie; there is no server-side session to revoke.
async fn logout(jar: CookieJar) -> Response {
    let removal = Cookie::build((IDENTITY_COOKIE, "")).path("/").build();
    (jar.remove(removal), Json(serde_json::json!({ "ok": true }))).into_response()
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

#[cfg(test)]
mod tests {
    use super::{is_reserved_identity, single_identity, IDENTITY_COOKIE};

    #[test]
    fn duplicate_identity_cookies_are_unauthenticated() {
        let headers = |cookies: &[&str]| {
            let mut map = axum::http::HeaderMap::new();
            for cookie in cookies {
                map.append("cookie", cookie.parse().unwrap());
            }
            map
        };
        assert_eq!(
            single_identity(&headers(&["a=1; saturn_user=u1"])).as_deref(),
            Some("u1")
        );
        for planted in [
            &["saturn_user=u1; saturn_user=planted"][..],
            &["saturn_user=u1", "saturn_user=planted"][..],
            &["saturn_userx=1"][..],
            &[][..],
        ] {
            assert!(single_identity(&headers(planted)).is_none(), "{planted:?}");
        }
    }

    /// The viz-server pins the same literal; drift breaks WS presence.
    #[test]
    fn cookie_name_is_the_cross_crate_literal() {
        assert_eq!(IDENTITY_COOKIE, "saturn_user");
    }

    #[test]
    fn reserved_identity_is_case_insensitive() {
        assert!(is_reserved_identity("system"));
        assert!(is_reserved_identity("SYSTEM"));
        assert!(!is_reserved_identity("system-2"));
    }
}
