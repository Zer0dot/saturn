//! Open identity (selfhost image): a plain `saturn_user=<user id>` cookie,
//! unsigned and without `Secure`, so it survives plain-HTTP origins on a VPN
//! or LAN. This is only a name tag; operator middleware separately verifies
//! human authority before granting access to runtime management.

use super::{db_error, error_response, validate_display_name, validate_timezone, AppState};
use crate::db::{self, User};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};

/// Identity cookie name; MUST stay byte-identical to the viz-server's
/// `OPEN_COOKIE_NAME` (separate crate). No `__Host-`: that prefix demands
/// `Secure`, which plain-HTTP non-localhost origins can never satisfy.
pub const OPEN_COOKIE_NAME: &str = "saturn_user";

/// 400 days — the longest lifetime browsers honor.
const COOKIE_MAX_AGE_SECS: i64 = 400 * 24 * 60 * 60;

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
        .filter(|(name, _)| name.trim() == OPEN_COOKIE_NAME)
        .map(|(_, value)| value.trim().to_string());
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Gates authed routes: the cookie's id must name an existing user.
pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(id) = single_identity(req.headers()) else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Not logged in");
    };
    if is_reserved_identity(&id) {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            "'system' is a reserved identity",
        );
    }
    let user = match db::get_user(&state.pool, &id).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Unknown user; log in again",
            );
        }
        Err(e) => return db_error(e),
    };
    req.extensions_mut().insert(user);
    next.run(req).await
}

/// Session lookup for public routes that redirect instead of 401ing (the
/// GitHub callbacks); `Ok(None)` for a missing cookie, reserved or unknown id.
pub async fn session_user(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<User>, sqlx::Error> {
    let Some(id) = single_identity(headers) else {
        return Ok(None);
    };
    if is_reserved_identity(&id) {
        return Ok(None);
    }
    db::get_user(&state.pool, &id).await
}

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/login", post(login))
}

pub fn authed_routes() -> Router<AppState> {
    super::user_routes().route("/logout", post(logout))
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
) -> Response {
    let trimmed = match validate_display_name(&body.display_name) {
        Ok(name) => name,
        Err(resp) => return resp,
    };
    let validated_tz = match validate_timezone(body.timezone.as_deref()) {
        Ok(tz) => tz,
        Err(resp) => return resp,
    };

    let existing = match db::get_user_by_name(&state.pool, trimmed).await {
        Ok(u) => u,
        Err(e) => return db_error(e),
    };
    let mut user = match existing {
        Some(u) if body.existing => u,
        Some(u) => return name_exists(&u.display_name),
        None => {
            match db::find_user_display_name_nocase(&state.pool, trimmed).await {
                Ok(Some(stored)) => return name_exists(&stored),
                Ok(None) => {}
                Err(e) => return db_error(e),
            }
            if let Err(msg) = db::check_user_name_available(&state.pool, trimmed).await {
                return error_response(StatusCode::CONFLICT, "name_collision", &msg);
            }
            match db::create_or_get_user_by_name(&state.pool, trimmed).await {
                Ok(u) => u,
                Err(e) => return super::login_name_error(e),
            }
        }
    };

    if let Some(tz) = validated_tz {
        if let Err(e) = db::set_user_timezone(&state.pool, &user.id, Some(&tz)).await {
            return db_error(e);
        }
        user.timezone = Some(tz);
    }

    let cookie = Cookie::build((OPEN_COOKIE_NAME, user.id.clone()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECS))
        .build();

    (jar.add(cookie), Json(user)).into_response()
}

/// Clears the browser cookie; there is no server-side session to revoke.
async fn logout(jar: CookieJar) -> Response {
    let removal = Cookie::build((OPEN_COOKIE_NAME, "")).path("/").build();
    (jar.remove(removal), Json(serde_json::json!({ "ok": true }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::{is_reserved_identity, single_identity, OPEN_COOKIE_NAME};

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
        assert_eq!(OPEN_COOKIE_NAME, "saturn_user");
    }

    #[test]
    fn reserved_identity_is_case_insensitive() {
        assert!(is_reserved_identity("system"));
        assert!(is_reserved_identity("SYSTEM"));
        assert!(!is_reserved_identity("system-2"));
    }
}
