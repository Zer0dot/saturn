//! Authentication: fake login, session middleware, user endpoints.
//!
//! Session identity is carried by a signed HTTP-only cookie (`saturn_session`)
//! containing the user id. Signing uses HMAC-SHA256 via `axum_extra::extract::cookie::SignedCookieJar`,
//! keyed off `SATURN_SESSION__SECRET`. The middleware gates every non-public route.

use super::{db_error, error_response, AppState};
use crate::db::{self, CreateUserWithIdError, User};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::str::FromStr;

/// Validate an IANA timezone string. Empty string treated as None for clearing.
/// Returns the normalized string on success, or an error message on failure.
pub(crate) fn parse_iana_timezone(raw: &str) -> Result<String, String> {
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

/// Name of the signed HTTP-only session cookie. Shared with the visualizer's
/// collaboration layer (both sides verify the same HMAC signature).
const COOKIE_NAME: &str = "saturn_session";
const MAX_DISPLAY_NAME_LEN: usize = 64;

// =============================================================================
// CurrentUser extractor
// =============================================================================

/// Extractor for handlers that need the authenticated user. The auth middleware
/// injects a `User` into request extensions before the handler runs; this
/// extractor simply pulls it out. Returning `INTERNAL_SERVER_ERROR` is dead
/// code in practice — if this fires, the middleware wiring is broken.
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

// =============================================================================
// Session middleware
// =============================================================================

/// Middleware that gates authed routes. On success, injects the resolved
/// `User` into request extensions for downstream `CurrentUser` extraction.
///
/// Auto-provisions a `users` row the first time a verified cookie carries an
/// id with no matching row. The HMAC check at `jar.get` is the trust anchor:
/// `SATURN_SESSION__SECRET` is shared only with the edge (which gates it
/// behind verified Google OAuth) and viz-server, so a forged sub cannot
/// reach this branch. Without this, the edge mints valid cookies for users
/// who don't exist in Saturn's DB and the visualizer enters a 401 → login →
/// 401 loop.
pub async fn require_auth(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(cookie) = jar.get(COOKIE_NAME) else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Not logged in");
    };
    let id = cookie.value();
    if id.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "'system' is a reserved identity",
        );
    }
    let user = match db::get_user(&state.pool, id).await {
        Ok(Some(u)) => u,
        Ok(None) => match auto_provision_user(&state.pool, id, state.session_key.master()).await {
            Ok(u) => u,
            Err(resp) => return resp,
        },
        Err(e) => return db_error(e),
    };
    req.extensions_mut().insert(user);
    next.run(req).await
}

/// Provision a user row for a verified cookie id. Picks an initial
/// display_name (sanitized cookie value, or a hash-derived fallback if the
/// primary collides with another user or an active agent title) and inserts
/// it. On the rare TOCTOU race where the pre-check passes but the INSERT
/// hits `users.display_name` UNIQUE, retries once with the fallback so the
/// caller is never permanently wedged at 500.
async fn auto_provision_user(
    pool: &SqlitePool,
    id: &str,
    fallback_salt: &[u8],
) -> Result<User, Response> {
    let primary = normalize_display_name_from_cookie(id);
    let initial_name = if is_display_name_taken(pool, &primary)
        .await
        .map_err(db_error)?
    {
        fallback_display_name_for(id, fallback_salt)
    } else {
        primary
    };
    match db::create_user_with_id(pool, id, &initial_name).await {
        Ok(u) => Ok(u),
        Err(CreateUserWithIdError::DisplayNameTaken(_)) => {
            let fallback = fallback_display_name_for(id, fallback_salt);
            match db::create_user_with_id(pool, id, &fallback).await {
                Ok(u) => Ok(u),
                Err(CreateUserWithIdError::Db(e)) => Err(db_error(e)),
                Err(other) => Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "user_provision_failed",
                    &other.to_string(),
                )),
            }
        }
        Err(CreateUserWithIdError::Db(e)) => Err(db_error(e)),
        Err(CreateUserWithIdError::SentinelId) => Err(error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "'system' is a reserved identity",
        )),
    }
}

/// Pre-INSERT check that the proposed display_name doesn't collide with an
/// existing user row OR an active agent title (the cross-namespace
/// invariant `check_user_name_available` enforces). Either collision routes
/// to the fallback name so the auto-provision path can't wedge.
async fn is_display_name_taken(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    if db::get_user_by_name(pool, name).await?.is_some() {
        return Ok(true);
    }
    Ok(db::check_user_name_available(pool, name).await.is_err())
}

/// Best-effort initial display_name derived from an opaque cookie value.
/// Drops ASCII control chars, truncates to `MAX_DISPLAY_NAME_LEN`, and
/// falls back to `"user"` if the result is empty. The id column is opaque
/// text and stores the cookie value verbatim; only display_name needs to
/// satisfy the schema's printable+bounded invariant.
fn normalize_display_name_from_cookie(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DISPLAY_NAME_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Deterministic per-id fallback display_name when the primary derivation
/// collides. SHA-256(salt || id), hex-encoded first 4 bytes — stable across
/// retries so concurrent requests for the same id converge on the same
/// fallback. The salt closes the pre-claim-wedge attack: without it,
/// `user-<sha256(sub)[..4]>` is publicly computable, letting an attacker
/// who knows a victim's Google sub pre-claim both the sub AND its fallback
/// via unauthenticated `POST /login` and wedge the victim's first cookie
/// at 500. Passing the session-cookie master key as salt makes the
/// fallback unpredictable without server compromise. Friend renames via
/// `PUT /me/display-name` post-login.
fn fallback_display_name_for(id: &str, salt: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(id.as_bytes());
    let hash = hasher.finalize();
    format!("user-{}", hex::encode(&hash[..4]))
}

// =============================================================================
// Routes
// =============================================================================

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/login", post(login))
}

pub fn authed_routes() -> Router<AppState> {
    Router::new()
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/me/display-name", put(set_my_display_name))
        .route("/me/timezone", put(set_my_timezone))
        .route("/users", get(list_users_handler))
}

// =============================================================================
// Handlers
// =============================================================================

#[derive(serde::Deserialize)]
struct LoginRequest {
    display_name: String,
    /// Optional IANA timezone (e.g. `"America/New_York"`). Sent by the
    /// visualizer on first login from `Intl.DateTimeFormat().resolvedOptions().timeZone`.
    /// Persisted on the user row so agents can look it up via `get_timezone`.
    #[serde(default)]
    timezone: Option<String>,
}

async fn login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Json(body): Json<LoginRequest>,
) -> Response {
    let trimmed = body.display_name.trim();
    if trimmed.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must not be empty",
        );
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_LEN {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must be at most 64 characters",
        );
    }
    // The sentinel `system` user owns BYOK provider keys and must never be
    // login-targetable. Case-insensitive so `System` / `SYSTEM` etc. are
    // also rejected. (The DB lookup is case-sensitive by default, so this
    // gate is what closes the "POST /login {display_name: \"system\"}" path
    // — without it the sentinel row would match and the caller would
    // assume the system identity.)
    if trimmed.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "'system' is a reserved display_name",
        );
    }

    let validated_tz = match body.timezone.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match parse_iana_timezone(raw) {
            Ok(tz) => Some(tz),
            Err(msg) => {
                return error_response(StatusCode::BAD_REQUEST, "invalid_timezone", &msg);
            }
        },
        None => None,
    };

    // Cross-namespace collision check fires ONLY for new-user creation —
    // returning users with an existing row bypass it (an agent created with
    // their name later shouldn't block them from logging back in; the agent
    // creation would have been blocked at that point).
    let existing = match db::get_user_by_name(&state.pool, trimmed).await {
        Ok(u) => u,
        Err(e) => return db_error(e),
    };
    if existing.is_none() {
        if let Err(msg) = db::check_user_name_available(&state.pool, trimmed).await {
            return error_response(StatusCode::CONFLICT, "name_collision", &msg);
        }
    }

    let mut user = match db::create_or_get_user_by_name(&state.pool, trimmed).await {
        Ok(u) => u,
        Err(e) => return db_error(e),
    };

    if let Some(tz) = validated_tz {
        if let Err(e) = db::set_user_timezone(&state.pool, &user.id, Some(&tz)).await {
            return db_error(e);
        }
        user.timezone = Some(tz);
    }

    let cookie = Cookie::build((COOKIE_NAME, user.id.clone()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .build();

    (jar.add(cookie), Json(user)).into_response()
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
    let trimmed = body.display_name.trim();
    if trimmed.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must not be empty",
        );
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_LEN {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "display_name must be at most 64 characters",
        );
    }
    if trimmed.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
            "'system' is a reserved display_name",
        );
    }
    // Cross-namespace agent-vs-user collision check (same guard as POST /login).
    if let Err(msg) = db::check_user_name_available(&state.pool, trimmed).await {
        return error_response(StatusCode::CONFLICT, "name_collision", &msg);
    }
    // Pre-check that the name isn't already held by a different user. This
    // covers the common case cheaply; the UPDATE below catches the same
    // collision under a TOCTOU race (two concurrent renames to the same
    // name) by inspecting the UNIQUE constraint error directly.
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
    let normalized = match body.timezone.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => match parse_iana_timezone(raw) {
            Ok(tz) => Some(tz),
            Err(msg) => {
                return error_response(StatusCode::BAD_REQUEST, "invalid_timezone", &msg);
            }
        },
        None => None,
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

async fn logout(jar: SignedCookieJar) -> Response {
    let removal = Cookie::build((COOKIE_NAME, "")).path("/").build();
    (jar.remove(removal), Json(serde_json::json!({ "ok": true }))).into_response()
}

async fn me(CurrentUser(user): CurrentUser) -> Json<User> {
    Json(user)
}

async fn list_users_handler(State(state): State<AppState>) -> Response {
    match db::list_users(&state.pool).await {
        Ok(users) => Json(users).into_response(),
        Err(e) => db_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_ascii_control_characters() {
        assert_eq!(
            normalize_display_name_from_cookie("abc\u{0007}def"),
            "abcdef"
        );
        assert_eq!(normalize_display_name_from_cookie("a\nb\tc"), "abc");
    }

    #[test]
    fn normalize_truncates_to_max_display_name_len() {
        let long = "a".repeat(120);
        let out = normalize_display_name_from_cookie(&long);
        assert_eq!(out.chars().count(), MAX_DISPLAY_NAME_LEN);
        assert!(out.chars().all(|c| c == 'a'));
    }

    #[test]
    fn normalize_empty_or_whitespace_falls_back_to_user() {
        assert_eq!(normalize_display_name_from_cookie(""), "user");
        assert_eq!(normalize_display_name_from_cookie("   "), "user");
        assert_eq!(normalize_display_name_from_cookie("\n\t"), "user");
    }

    #[test]
    fn normalize_passes_normal_sub_unchanged() {
        let sub = "100000000000000000001";
        assert_eq!(normalize_display_name_from_cookie(sub), sub);
    }

    #[test]
    fn fallback_is_deterministic_per_salt_and_id() {
        let salt = b"server-secret-bytes";
        let a = fallback_display_name_for("sub-12345", salt);
        let b = fallback_display_name_for("sub-12345", salt);
        assert_eq!(a, b);
        assert!(a.starts_with("user-"));
        assert_eq!(a.len(), "user-".len() + 8); // 8 hex chars
    }

    #[test]
    fn fallback_differs_across_salts() {
        // Closes the pre-claim-wedge MED: with a server-side salt, the
        // fallback cannot be precomputed by anyone who doesn't have the
        // session secret. Two different salts must produce two different
        // fallbacks for the same id.
        let id = "sub-12345";
        let a = fallback_display_name_for(id, b"salt-A-aaaaaaaaaaaaaaaaaaaaaaaa");
        let b = fallback_display_name_for(id, b"salt-B-bbbbbbbbbbbbbbbbbbbbbbbb");
        assert_ne!(a, b, "salt must affect the fallback name");
    }

    #[test]
    fn fallback_differs_across_ids() {
        let salt = b"any-salt";
        let a = fallback_display_name_for("sub-aaa", salt);
        let b = fallback_display_name_for("sub-bbb", salt);
        assert_ne!(a, b);
    }
}
