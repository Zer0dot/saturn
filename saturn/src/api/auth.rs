//! Authentication: login, session middleware, user endpoints.
//!
//! Session identity: signed HTTP-only cookie (`__Host-saturn_session`),
//! HMAC-SHA256 via `SignedCookieJar`, keyed by `SATURN_SESSION__SECRET`. The
//! signed value is `<identity>:<nonce>`; the nonce keys a local sessions row
//! (revocation + idle/absolute expiry). Middleware gates every non-public
//! route; `[tenant]` config adds owner-binding + edge-transit proof.

use super::{db_error, error_response, AppState};
use crate::db::{self, CreateUserWithIdError, SessionCheck, User};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::str::FromStr;
use subtle::ConstantTimeEq;

/// Validates an IANA timezone string (empty = None); normalized or error.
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

/// Signed HTTP-only session cookie name; MUST stay byte-identical to
/// `saturn_app_auth::COOKIE_NAME` (separate cargo root). `__Host-` requires
/// Secure + Path=/ + no Domain on every Set-Cookie carrying it.
const COOKIE_NAME: &str = "__Host-saturn_session";
const MAX_DISPLAY_NAME_LEN: usize = 64;

/// Session cookie Max-Age; mirrors the edge minter's 30-day lifetime.
const COOKIE_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;

/// Request header carrying the edge-transit proof; MUST stay byte-identical
/// to `saturn_app_auth::EDGE_PROOF_HEADER` (separate cargo root).
const EDGE_PROOF_HEADER: &str = "x-saturn-edge-proof";

/// Split a verified cookie value into `(identity, nonce)`. The nonce is
/// base64url (never ':'), so the LAST ':' is always the delimiter even when
/// the identity is itself `provider:sub`.
pub(crate) fn split_session_value(value: &str) -> Option<(&str, &str)> {
    value.rsplit_once(':')
}

/// Random per-login session nonce: 16 bytes, URL-safe base64 (no ':' or '=').
fn random_session_nonce() -> String {
    use base64::Engine;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Session nonce of the authenticated request, injected by `require_auth`
/// so logout can revoke exactly the caller's session.
#[derive(Clone)]
pub struct SessionNonce(pub String);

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

/// Gates `/api/v1`: rejects requests lacking the edge-transit proof when
/// `[tenant] edge_proof` is set. The proof arrives as a header (local proxy
/// mode) or inside `fly-replay-src`'s `state=` (Fly replays the original
/// request; edge-injected headers are lost). No-op when unset (dev).
pub async fn require_edge_proof(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.config.tenant.edge_proof.as_deref() else {
        return next.run(req).await;
    };
    if has_edge_proof(req.headers(), expected) {
        return next.run(req).await;
    }
    error_response(
        StatusCode::FORBIDDEN,
        "edge_proof_required",
        "Request did not transit the edge",
    )
}

fn has_edge_proof(headers: &axum::http::HeaderMap, expected: &str) -> bool {
    if let Some(v) = headers.get(EDGE_PROOF_HEADER) {
        if bool::from(v.as_bytes().ct_eq(expected.as_bytes())) {
            return true;
        }
    }
    // fly-replay-src: `instance=...;region=...;t=...;state=<proof>` — check
    // every value; a client-smuggled duplicate can't carry the right secret.
    for v in headers.get_all("fly-replay-src") {
        let Ok(s) = v.to_str() else { continue };
        for part in s.split(';') {
            if let Some(state_val) = part.trim().strip_prefix("state=") {
                if bool::from(state_val.as_bytes().ct_eq(expected.as_bytes())) {
                    return true;
                }
            }
        }
    }
    false
}

/// Gates authed routes; injects the resolved User + SessionNonce into request
/// extensions. The signed value is `<identity>:<nonce>`: the nonce row must
/// not be revoked/expired, and when `[tenant] owner` is set only the owner
/// (or an already-provisioned user) is authorized — auto-provision of
/// arbitrary verified identities is owner-only in tenant mode.
pub async fn require_auth(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(cookie) = jar.get(COOKIE_NAME) else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Not logged in");
    };
    let Some((id, nonce)) =
        split_session_value(cookie.value()).map(|(i, n)| (i.to_string(), n.to_string()))
    else {
        // Pre-nonce cookie shape — force a fresh login.
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Session format outdated; log in again",
        );
    };
    let id = id.as_str();
    if id.eq_ignore_ascii_case(crate::db::SYSTEM_USER_ID) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "'system' is a reserved identity",
        );
    }
    if let Some(owner) = state.config.tenant.owner.as_deref() {
        let is_owner = id == owner;
        if !is_owner {
            // Non-owner identities pass only if explicitly provisioned.
            match db::get_user(&state.pool, id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return error_response(
                        StatusCode::FORBIDDEN,
                        "not_tenant_member",
                        "This identity is not provisioned for this tenant",
                    );
                }
                Err(e) => return db_error(e),
            }
        }
    }
    match db::check_session(&state.pool, &nonce, id).await {
        Ok(SessionCheck::Valid) => {}
        Ok(SessionCheck::Revoked) | Ok(SessionCheck::IdentityMismatch) => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Session revoked");
        }
        Ok(SessionCheck::Expired) => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Session expired");
        }
        Err(e) => return db_error(e),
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
    req.extensions_mut().insert(SessionNonce(nonce));
    next.run(req).await
}

/// Provisions a user row for a verified cookie id, picking a sanitized or
/// hash-fallback display_name. Retries once with the fallback on a TOCTOU
/// UNIQUE-constraint race so the caller never wedges at 500.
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

/// True if `name` collides with an existing user row or an active agent title
/// (cross-namespace check); either case routes auto-provision to the fallback.
async fn is_display_name_taken(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    if db::get_user_by_name(pool, name).await?.is_some() {
        return Ok(true);
    }
    Ok(db::check_user_name_available(pool, name).await.is_err())
}

/// Derives an initial display_name from a cookie: strips the `<provider>:`
/// prefix of a namespaced identity (the bare sub is friendlier and the id
/// column keeps the raw value), strips control chars, truncates, falls back to
/// "user" if empty.
fn normalize_display_name_from_cookie(raw: &str) -> String {
    let raw = raw.rsplit_once(':').map_or(raw, |(_, sub)| sub);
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

/// Deterministic per-id fallback: SHA-256(salt||id), hex first 4 bytes.
/// The salt (session master key) blocks pre-claim wedging: without it the
/// name is publicly computable and pre-claimable via unauthenticated login.
fn fallback_display_name_for(id: &str, salt: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(id.as_bytes());
    let hash = hasher.finalize();
    format!("user-{}", hex::encode(&hash[..4]))
}

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/login", post(login))
}

pub fn authed_routes() -> Router<AppState> {
    // SameSite=Lax is the only CSRF defense, so every state mutation MUST be
    // POST/PUT/DELETE — a GET here would be CSRF-navigable. Keep GET side-effect-free.
    Router::new()
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/me/display-name", put(set_my_display_name))
        .route("/me/timezone", put(set_my_timezone))
        .route("/users", get(list_users_handler))
}

#[derive(serde::Deserialize)]
struct LoginRequest {
    display_name: String,
    /// Optional IANA timezone (e.g. `"America/New_York"`), persisted so
    /// agents can look it up via `get_timezone`.
    #[serde(default)]
    timezone: Option<String>,
}

async fn login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Json(body): Json<LoginRequest>,
) -> Response {
    // Tenant mode: OAuth (edge) is the sole identity path. A display-name
    // login would self-provision a users row that satisfies owner-binding's
    // non-owner allowance, sidestepping the intended single-owner binding.
    if state.config.tenant.owner.is_some() {
        return error_response(
            StatusCode::FORBIDDEN,
            "login_disabled",
            "Display-name login is disabled in tenant mode",
        );
    }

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
    // system is a sentinel owning BYOK keys — never login-targetable.
    // Case-insensitive gate; DB lookup alone is case-sensitive.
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

    // Collision check runs only for new users — returning users bypass it (an
    // agent taking their name later would already have been blocked).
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

    // Fresh nonce per login: pre-register the session row so issued_at is
    // the true login time, not the first authed request.
    let nonce = random_session_nonce();
    if let Err(e) = db::check_session(&state.pool, &nonce, &user.id).await {
        return db_error(e);
    }

    // Secure + Path=/ + no Domain are mandatory for the __Host- name; Secure
    // is fine in dev — localhost is a secure context.
    let cookie = Cookie::build((COOKIE_NAME, format!("{}:{nonce}", user.id)))
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECS))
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
    // Cross-namespace agent-vs-user check (same guard as POST /login).
    if let Err(msg) = db::check_user_name_available(&state.pool, trimmed).await {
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

/// Revokes the caller's session row (the same cookie stops verifying) and
/// clears the browser cookie.
async fn logout(
    State(state): State<AppState>,
    axum::Extension(SessionNonce(nonce)): axum::Extension<SessionNonce>,
    jar: SignedCookieJar,
) -> Response {
    if let Err(e) = db::revoke_session(&state.pool, &nonce).await {
        return db_error(e);
    }
    // Secure + Path=/ keep the removal cookie __Host--valid.
    let removal = Cookie::build((COOKIE_NAME, ""))
        .path("/")
        .secure(true)
        .build();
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
    fn normalize_strips_provider_prefix() {
        assert_eq!(
            normalize_display_name_from_cookie("google:100000000000000000001"),
            "100000000000000000001"
        );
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
