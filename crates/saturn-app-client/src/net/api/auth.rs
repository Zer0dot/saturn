use serde::Deserialize;

use super::{get, post, put, AuthError, BASE_URL};
use crate::models::User;

// ============================================================================
// Auth endpoints — see docs/api/http.md → Auth, docs/api/models.md → User
// ============================================================================

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    error: String,
    #[allow(dead_code)]
    #[serde(default)]
    code: String,
}

/// `POST /login {display_name, timezone?}` — creates or fetches the user,
/// sets the `saturn_session` cookie. The browser handles cookie storage
/// automatically. `timezone` is the browser's IANA zone name; if `None`,
/// the field is omitted from the body (server keeps any previously-stored
/// value rather than clearing it).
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
        // Try to parse the structured error body for the user-facing message.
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

/// `PUT /me/display-name {display_name}` — rename the current user. Primary
/// use case: edge-OAuth onboarding where Saturn auto-provisioned the row
/// with a `user-<8hex>` fallback (name collision) and the user wants a real
/// name. Trimmed + 64-char cap + reserved `"system"` rejected server-side;
/// collisions with existing users / active agent titles return 409.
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

/// `PUT /me/timezone {timezone}` — set, change, or clear the stored zone.
/// `Some(tz)` writes; `None` sends JSON null to clear.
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

/// `POST /logout` — clears the session cookie. Best-effort: callers usually
/// ignore the result and clear local state regardless.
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

/// `GET /me` — returns the current user, or `Unauthorized` if there's no
/// valid session cookie. Used for the initial bootstrap probe.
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
        "fetch_me returned status {status}"
    )))
}

/// `GET /users` — full list of users who've ever logged in. Used to resolve
/// sender display names for multi-user message attribution. Not called in the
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
