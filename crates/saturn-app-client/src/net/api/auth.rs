use serde::Deserialize;

use super::{get, post, put, AuthError, BASE_URL};
use crate::models::User;

#[derive(Debug, Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    name: Option<String>,
}

pub async fn authorize_operator(token: &str) -> Result<(), AuthError> {
    let response = post(&format!("{BASE_URL}/operator/session"))
        .json(&serde_json::json!({ "token": token }))
        .map_err(|_| AuthError::Network("Browser authorization failed".into()))?
        .send()
        .await
        .map_err(|_| {
            AuthError::Network(
                "Browser authorization failed; reopen Saturn from the launcher".into(),
            )
        })?;
    if response.status() == 204 {
        Ok(())
    } else {
        Err(AuthError::Network(
            "Browser authorization rejected; reopen Saturn from the launcher".into(),
        ))
    }
}

/// `POST /login {display_name, timezone?, existing?}` — creates/fetches the
/// user, sets the identity cookie. `timezone` omitted → server keeps any
/// previously-stored value. `existing` confirms reusing a taken name (open
/// auth answers `409 name_exists` without it; hosted ignores the flag).
pub async fn login(
    display_name: &str,
    timezone: Option<&str>,
    existing: bool,
) -> Result<(User, bool), AuthError> {
    let body = login_body(display_name, timezone, existing);
    let resp = post(&format!("{BASE_URL}/login"))
        .json(&body)
        .map_err(|e| AuthError::Network(format!("login serialize failed: {e}")))?
        .send()
        .await
        .map_err(|e| AuthError::Network(format!("login request failed: {e}")))?;

    let status = resp.status();
    if status == 200 {
        resp.json::<User>()
            .await
            .map_err(|e| AuthError::Network(format!("login parse failed: {e}")))?;
        // An invite opened while signed out is redeemed before the member-gated `/me`.
        let _ = super::accept_pending_invite().await;
        return fetch_me().await;
    }
    if status == 400 || status == 409 {
        let body = resp.json::<ApiErrorBody>().await.ok();
        return Err(classify_login_rejection(status, body, display_name));
    }
    Err(AuthError::Network(format!(
        "login returned status {status}"
    )))
}

/// `existing` is sent explicitly: a first submit must say `false`, or the
/// server would silently log into a taken name instead of asking.
fn login_body(display_name: &str, timezone: Option<&str>, existing: bool) -> serde_json::Value {
    let mut body = serde_json::json!({ "display_name": display_name, "existing": existing });
    if let Some(tz) = timezone {
        body["timezone"] = serde_json::Value::String(tz.to_string());
    }
    body
}

/// 409 `name_exists` carries the stored name (body `name`, else the typed
/// one); any other 400/409 is a user-readable reason (`invalid_display_name`,
/// agent-title `name_collision`).
fn classify_login_rejection(
    status: u16,
    body: Option<ApiErrorBody>,
    display_name: &str,
) -> AuthError {
    match body {
        Some(b) if status == 409 && b.code == "name_exists" => {
            AuthError::NameExists(b.name.unwrap_or_else(|| display_name.trim().to_string()))
        }
        Some(b) => AuthError::InvalidDisplayName(b.error),
        None if status == 409 => AuthError::InvalidDisplayName("that name is taken".to_string()),
        None => AuthError::InvalidDisplayName("invalid display name".to_string()),
    }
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

fn forbidden_me_message(body: Option<ApiErrorBody>) -> &'static str {
    if body.is_some_and(|body| body.error == "not_canvas_member") {
        "You are not a member of this canvas; ask a member for an invite link"
    } else {
        "Browser authorization required; reopen Saturn from the trusted launcher"
    }
}

/// Only the ordinary local launcher path can use Default's scoped cookie to
/// prepare a child. Hosted and Tailnet keep their existing ingress authority.
pub(super) async fn local_canvas_session(invite: Option<&str>) -> Option<u16> {
    if cfg!(feature = "hosted") {
        return None;
    }
    let canvas_id = saturn_app_client::canvas::prefix().strip_prefix("/c/")?;
    let location = web_sys::window()?.location();
    if location.protocol().ok()?.as_str() != "http:"
        || !matches!(
            location.hostname().ok()?.as_str(),
            "localhost" | "127.0.0.1" | "[::1]"
        )
    {
        return None;
    }
    let mut body = serde_json::json!({ "canvas_id": canvas_id });
    if let Some(invite) = invite {
        body["invite"] = serde_json::Value::String(invite.to_string());
    }
    post("/api/v1/operator/canvas-session")
        .json(&body)
        .ok()?
        .send()
        .await
        .ok()
        .map(|response| response.status())
}

pub(super) async fn missing_operator_authority(response: &gloo_net::http::Response) -> bool {
    response.status() == 403
        && response
            .json::<ApiErrorBody>()
            .await
            .is_ok_and(|body| authority_required(&body))
}

fn authority_required(body: &ApiErrorBody) -> bool {
    body.code == "human_authority_required"
}

fn history_capability(header: Option<&str>) -> Result<bool, AuthError> {
    match header {
        Some("1") => Ok(true),
        None => Ok(false),
        Some(_) => Err(AuthError::Network("Unsupported history protocol".into())),
    }
}

/// `GET /me` — current user, or `Unauthorized`; used for the bootstrap probe.
pub async fn fetch_me() -> Result<(User, bool), AuthError> {
    let mut allow_handoff = true;
    loop {
        let resp = get(&format!("{BASE_URL}/me"))
            .send()
            .await
            .map_err(|e| AuthError::Network(format!("fetch_me request failed: {e}")))?;
        match resp.status() {
            200 => {
                let history_sync =
                    history_capability(resp.headers().get("Saturn-History-Sync").as_deref())?;
                let user = resp
                    .json::<User>()
                    .await
                    .map_err(|e| AuthError::Network(format!("fetch_me parse failed: {e}")))?;
                return Ok((user, history_sync));
            }
            401 => return Err(AuthError::Unauthorized),
            403 => {
                let body = resp.json::<ApiErrorBody>().await.ok();
                if allow_handoff && body.as_ref().is_some_and(authority_required) {
                    match local_canvas_session(None).await {
                        Some(204) => {
                            allow_handoff = false;
                            continue;
                        }
                        Some(401) => return Err(AuthError::Unauthorized),
                        _ => {}
                    }
                }
                return Err(AuthError::Network(forbidden_me_message(body).into()));
            }
            410 => {
                return Err(AuthError::Network(
                    "This canvas was retired. Open Saturn's home to continue.".into(),
                ))
            }
            status => {
                return Err(AuthError::Network(format!(
                    "{FETCH_ME_STATUS_PREFIX}{status}"
                )))
            }
        }
    }
}

/// `fetch_me` for the bootstrap probe: retries gateway statuses (502/503/504)
/// with backoff — the reverse proxy can be up before the runtime listens.
pub async fn fetch_me_bootstrap() -> Result<(User, bool), AuthError> {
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
    #[test]
    fn only_missing_capability_selects_legacy_history() {
        assert!(super::history_capability(Some("1")).unwrap());
        assert!(!super::history_capability(None).unwrap());
        assert!(super::history_capability(Some("1, 0")).is_err());
    }

    use super::FETCH_ME_STATUS_PREFIX;
    use super::{
        classify_login_rejection, is_transient_gateway, login_body, ApiErrorBody, AuthError,
    };

    #[test]
    fn first_submit_sends_existing_false_and_omits_a_missing_timezone() {
        let body = login_body("ada", None, false);
        assert_eq!(body["display_name"], "ada");
        assert_eq!(body["existing"], false);
        assert!(body.get("timezone").is_none());
    }

    #[test]
    fn confirmed_submit_sends_existing_true_and_the_timezone() {
        let body = login_body("ada", Some("Europe/Berlin"), true);
        assert_eq!(body["existing"], true);
        assert_eq!(body["timezone"], "Europe/Berlin");
    }

    fn body(code: &str, error: &str) -> Option<ApiErrorBody> {
        Some(ApiErrorBody {
            error: error.to_string(),
            code: code.to_string(),
            name: None,
        })
    }

    #[test]
    fn name_exists_409_carries_the_taken_name() {
        match classify_login_rejection(
            409,
            body("name_exists", "a user named 'ada' exists"),
            " ada ",
        ) {
            AuthError::NameExists(name) => assert_eq!(name, "ada"),
            other => panic!("expected NameExists, got {other:?}"),
        }
    }

    #[test]
    fn name_exists_409_prefers_the_stored_name_from_the_body() {
        let mut rejection = body("name_exists", "a user named 'Zer0dot' already exists");
        if let Some(b) = rejection.as_mut() {
            b.name = Some("Zer0dot".to_string());
        }
        match classify_login_rejection(409, rejection, "zer0dot") {
            AuthError::NameExists(name) => assert_eq!(name, "Zer0dot"),
            other => panic!("expected NameExists, got {other:?}"),
        }
    }

    #[test]
    fn other_rejections_surface_the_server_reason() {
        for (status, code) in [(409, "name_collision"), (400, "invalid_display_name")] {
            match classify_login_rejection(status, body(code, "reason"), "x") {
                AuthError::InvalidDisplayName(msg) => assert_eq!(msg, "reason"),
                other => panic!("expected InvalidDisplayName, got {other:?}"),
            }
        }
    }

    #[test]
    fn unparseable_rejection_bodies_get_a_generic_reason() {
        assert!(matches!(
            classify_login_rejection(409, None, "x"),
            AuthError::InvalidDisplayName(m) if m == "that name is taken"
        ));
        assert!(matches!(
            classify_login_rejection(400, None, "x"),
            AuthError::InvalidDisplayName(m) if m == "invalid display name"
        ));
    }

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
