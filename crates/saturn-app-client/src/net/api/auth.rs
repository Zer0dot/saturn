use serde::Deserialize;

use super::{get, post, put, AuthError, BASE_URL};
use crate::models::User;

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    error: String,
    #[allow(dead_code)]
    #[serde(default)]
    code: String,
}

/// `POST /login {display_name, timezone?}` — creates/fetches the user, sets the
/// session cookie. `timezone` omitted → server keeps any previously-stored value.
pub async fn login(display_name: &str, timezone: Option<&str>) -> Result<User, AuthError> {
    let mut body = serde_json::json!({ "display_name": display_name });
    if let Some(tz) = timezone {
        body["timezone"] = serde_json::Value::String(tz.to_string());
    }
    let resp = post(&format!("{BASE_URL}/login"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("login serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("login request failed: {e}")))?;

    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("login parse failed: {e}")));
    }
    if status == 400 {
        let msg = resp
            .json::<ApiErrorBody>()
            .await
            .map(|b| b.error)
            .unwrap_or_else(|_| "invalid display name".to_string());
        return Err(AuthError::InvalidDisplayName(msg));
    }
    Err(AuthError::Network(format!(
        "login returned status {status}"
    )))
}

/// `PUT /me/display-name {display_name}` — rename current user (e.g. an OAuth
/// fallback `user-<8hex>`). Rejects >64 chars, `"system"`, name collisions (409).
pub async fn set_display_name(display_name: &str) -> Result<User, AuthError> {
    let body = serde_json::json!({ "display_name": display_name });
    let resp = put(&format!("{BASE_URL}/me/display-name"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("set_display_name serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("set_display_name request failed: {e}")))?;

    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("set_display_name parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    if status == 400 || status == 409 {
        let msg = resp
            .json::<ApiErrorBody>()
            .await
            .map(|b| b.error)
            .unwrap_or_else(|_| match status {
                400 => "invalid display name".to_string(),
                409 => "that name is taken".to_string(),
                _ => "rename failed".to_string(),
            });
        return Err(AuthError::InvalidDisplayName(msg));
    }
    Err(AuthError::Network(format!(
        "set_display_name returned status {status}"
    )))
}

/// `PUT /me/timezone {timezone}` — `Some(tz)` writes, `None` clears (JSON null).
pub async fn set_timezone(timezone: Option<&str>) -> Result<(), AuthError> {
    let body = serde_json::json!({
        "timezone": timezone.map_or(serde_json::Value::Null, |s| s.into()),
    });
    let resp = put(&format!("{BASE_URL}/me/timezone"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("set_timezone serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("set_timezone request failed: {e}")))?;

    let status = resp.status();
    if status == 204 {
        return Ok(());
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!(
        "set_timezone returned status {status}"
    )))
}

/// `POST /logout` — clears cookie; best-effort, caller clears state regardless.
pub async fn logout() -> Result<(), AuthError> {
    let resp = post(&format!("{BASE_URL}/logout"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("logout request failed: {e}")))?;
    if resp.ok() {
        Ok(())
    } else if resp.status() == 401 {
        Err(AuthError::Unauthorized)
    } else {
        Err(AuthError::Network(format!(
            "logout returned status {}",
            resp.status()
        )))
    }
}

/// Shared by `fetch_me`'s unexpected-status error and the retry classifier —
/// a one-sided edit would silently stop `fetch_me_bootstrap` from retrying.
const FETCH_ME_STATUS_PREFIX: &str = "fetch_me returned status ";

/// `GET /me` — current user, or `Unauthorized`; used for the bootstrap probe.
pub async fn fetch_me() -> Result<User, AuthError> {
    let resp = get(&format!("{BASE_URL}/me"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("fetch_me request failed: {e}")))?;
    let status = resp.status();
    if status == 200 {
        return resp
            .json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("fetch_me parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!(
        "{FETCH_ME_STATUS_PREFIX}{status}"
    )))
}

/// `fetch_me` for the bootstrap probe: retries gateway statuses (502/503/504)
/// with backoff — the reverse proxy can be up before the runtime listens.
pub async fn fetch_me_bootstrap() -> Result<User, AuthError> {
    for delay_ms in [500u32, 1000, 2000, 4000] {
        match fetch_me().await {
            Err(AuthError::Network(msg)) if is_transient_gateway(&msg) => {
                gloo_timers::future::TimeoutFuture::new(delay_ms).await;
            }
            other => return other,
        }
    }
    fetch_me().await
}

/// True only for `fetch_me`'s own unexpected-status error carrying 502/503/504.
fn is_transient_gateway(msg: &str) -> bool {
    matches!(
        msg.strip_prefix(FETCH_ME_STATUS_PREFIX),
        Some("502" | "503" | "504")
    )
}

/// `GET /users` — all users ever logged in; resolves sender names for attribution.
pub async fn fetch_users() -> Result<Vec<User>, AuthError> {
    let resp = get(&format!("{BASE_URL}/users"))
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("fetch_users request failed: {e}")))?;
    let status = resp.status();
    if status == 200 {
        return resp
            .json::<Vec<User>>()
            .await
            .map_err(|e| AuthError::Network(format!("fetch_users parse failed: {e}")));
    }
    if status == 401 {
        return Err(AuthError::Unauthorized);
    }
    Err(AuthError::Network(format!(
        "fetch_users returned status {status}"
    )))
}

#[cfg(test)]
mod tests {
    use super::{is_transient_gateway, FETCH_ME_STATUS_PREFIX};

    #[test]
    fn gateway_statuses_are_transient() {
        for s in ["502", "503", "504"] {
            assert!(is_transient_gateway(&format!(
                "{FETCH_ME_STATUS_PREFIX}{s}"
            )));
        }
    }

    #[test]
    fn other_errors_are_not_transient() {
        assert!(!is_transient_gateway("fetch_me returned status 500"));
        assert!(!is_transient_gateway("fetch_me returned status 401"));
        assert!(!is_transient_gateway("fetch_me request failed: err 502"));
        assert!(!is_transient_gateway("fetch_me parse failed: eof"));
    }
}
