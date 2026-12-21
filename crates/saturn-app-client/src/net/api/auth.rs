use serde_json::json;

use super::{get, post, put, ApiError, AuthError, Call, ErrorBody, Stage};
use crate::models::User;

pub async fn authorize_operator(token: &str) -> Result<(), AuthError> {
    let result = post("operator/session")
        .body(json!({ "token": token }))
        .accept(204..=204)
        .unit::<ApiError>("authorize_operator")
        .await;
    result.map_err(|e| AuthError::Network(operator_failure(e.stage).into()))
}

fn operator_failure(stage: Stage) -> &'static str {
    match stage {
        Stage::Build => "Browser authorization failed",
        Stage::Send => "Browser authorization failed; reopen Saturn from the launcher",
        _ => "Browser authorization rejected; reopen Saturn from the launcher",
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
    let result = post("login")
        .body(login_body(display_name, timezone, existing))
        .accept(200..=200)
        .json::<User, ApiError>("login")
        .await;
    match result {
        Ok(_) => {
            // An invite opened while signed out is redeemed before the member-gated `/me`.
            let _ = super::accept_pending_invite().await;
            fetch_me().await
        }
        Err(e) => match e.status() {
            Some(status @ (400 | 409)) => {
                Err(classify_login_rejection(status, e.body(), display_name))
            }
            _ => Err(AuthError::Network(e.into())),
        },
    }
}

/// `existing` is sent explicitly: a first submit must say `false`, or the
/// server would silently log into a taken name instead of asking.
fn login_body(display_name: &str, timezone: Option<&str>, existing: bool) -> serde_json::Value {
    let mut body = json!({ "display_name": display_name, "existing": existing });
    if let Some(tz) = timezone {
        body["timezone"] = serde_json::Value::String(tz.to_string());
    }
    body
}

/// 409 `name_exists` carries the stored name (body `name`, else the typed
/// one); any other 400/409 is a user-readable reason (`invalid_display_name`,
/// agent-title `name_collision`).
fn classify_login_rejection(status: u16, body: Option<ErrorBody>, display_name: &str) -> AuthError {
    match body {
        Some(b) if status == 409 && b.code == "name_exists" => {
            AuthError::NameExists(b.name.unwrap_or_else(|| display_name.trim().to_string()))
        }
        body => display_name_rejection(status, body),
    }
}

/// A 400/409 display-name rejection: the server's reason, else a generic one.
fn display_name_rejection(status: u16, body: Option<ErrorBody>) -> AuthError {
    AuthError::InvalidDisplayName(match body {
        Some(b) => b.error,
        None if status == 409 => "that name is taken".to_string(),
        None => "invalid display name".to_string(),
    })
}

/// `PUT /me/display-name {display_name}` — rename current user (e.g. an OAuth
/// fallback `user-<8hex>`). Rejects >64 chars, `"system"`, name collisions (409).
pub async fn set_display_name(display_name: &str) -> Result<User, AuthError> {
    let result = put("me/display-name")
        .body(json!({ "display_name": display_name }))
        .accept(200..=200)
        .json::<User, ApiError>("set_display_name")
        .await;
    result.map_err(|e| match e.status() {
        Some(status @ (400 | 409)) => display_name_rejection(status, e.body()),
        _ => e.into(),
    })
}

/// `PUT /me/timezone {timezone}` — `Some(tz)` writes, `None` clears (JSON null).
pub async fn set_timezone(timezone: Option<&str>) -> Result<(), AuthError> {
    put("me/timezone")
        .body(json!({ "timezone": timezone }))
        .accept(204..=204)
        .unit("set_timezone")
        .await
}

/// `POST /logout` — clears cookie; best-effort, caller clears state regardless.
pub async fn logout() -> Result<(), AuthError> {
    post("logout").unit("logout").await
}

/// Shared by `fetch_me`'s unexpected-status error and the retry classifier —
/// a one-sided edit would silently stop `fetch_me_bootstrap` from retrying.
const FETCH_ME_STATUS_PREFIX: &str = "fetch_me returned status ";

fn forbidden_me_message(body: Option<ErrorBody>) -> &'static str {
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
    let mut body = json!({ "canvas_id": canvas_id });
    if let Some(invite) = invite {
        body["invite"] = serde_json::Value::String(invite.to_string());
    }
    let session = gloo_net::http::Request::post("/api/v1/operator/canvas-session");
    Call::new(session).body(body).status().await
}

/// A 403 `human_authority_required`: the launcher may grant canvas authority.
pub(super) fn authority_required(body: &ErrorBody) -> bool {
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
        let e = match get("me").accept(200..=200).send("fetch_me").await {
            Ok(resp) => {
                let history_sync =
                    history_capability(resp.headers().get("Saturn-History-Sync").as_deref())?;
                let user = resp
                    .json::<User>()
                    .await
                    .map_err(|e| AuthError::Network(format!("fetch_me parse failed: {e}")))?;
                return Ok((user, history_sync));
            }
            Err(e) => e,
        };
        let body = e.body();
        let handoff = allow_handoff && body.as_ref().is_some_and(authority_required);
        if e.status() == Some(403) && handoff {
            match local_canvas_session(None).await {
                Some(204) => {
                    allow_handoff = false;
                    continue;
                }
                Some(401) => return Err(AuthError::Unauthorized),
                _ => {}
            }
        }
        return Err(match e.status() {
            None => AuthError::Network(e.into()),
            Some(401) => AuthError::Unauthorized,
            Some(403) => AuthError::Network(forbidden_me_message(body).into()),
            Some(410) => AuthError::Network(
                "This canvas was retired. Open Saturn's home to continue.".into(),
            ),
            Some(status) => AuthError::Network(format!("{FETCH_ME_STATUS_PREFIX}{status}")),
        });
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
    get("users").accept(200..=200).json("fetch_users").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_missing_capability_selects_legacy_history() {
        assert!(history_capability(Some("1")).unwrap());
        assert!(!history_capability(None).unwrap());
        assert!(history_capability(Some("1, 0")).is_err());
    }

    #[test]
    fn login_body_always_says_existing_and_omits_a_missing_timezone() {
        let first = login_body("ada", None, false);
        assert_eq!(first["display_name"], "ada");
        assert_eq!(first["existing"], false);
        assert!(first.get("timezone").is_none());
        let confirmed = login_body("ada", Some("Europe/Berlin"), true);
        assert_eq!(confirmed["existing"], true);
        assert_eq!(confirmed["timezone"], "Europe/Berlin");
    }

    fn body(code: &str, error: &str, name: Option<&str>) -> Option<ErrorBody> {
        Some(ErrorBody {
            error: error.to_string(),
            code: code.to_string(),
            name: name.map(str::to_string),
        })
    }

    #[test]
    fn name_exists_409_carries_the_stored_name_else_the_typed_one() {
        for (stored, expected) in [(None, "ada"), (Some("Ada"), "Ada")] {
            match classify_login_rejection(409, body("name_exists", "exists", stored), " ada ") {
                AuthError::NameExists(name) => assert_eq!(name, expected),
                other => panic!("expected NameExists, got {other:?}"),
            }
        }
    }

    #[test]
    fn other_rejections_surface_the_server_reason_or_a_generic_one() {
        for (status, rejection, expected) in [
            (409, body("name_collision", "reason", None), "reason"),
            (400, body("invalid_display_name", "reason", None), "reason"),
            (409, None, "that name is taken"),
            (400, None, "invalid display name"),
        ] {
            match classify_login_rejection(status, rejection, "x") {
                AuthError::InvalidDisplayName(msg) => assert_eq!(msg, expected),
                other => panic!("expected InvalidDisplayName, got {other:?}"),
            }
        }
    }

    #[test]
    fn operator_authorization_failures_name_the_failed_step() {
        let rejected = "Browser authorization rejected; reopen Saturn from the launcher";
        for (stage, expected) in [
            (Stage::Build, "Browser authorization failed"),
            (
                Stage::Send,
                "Browser authorization failed; reopen Saturn from the launcher",
            ),
            (Stage::Status(401), rejected),
            (Stage::Status(200), rejected),
            (Stage::Decode, rejected),
        ] {
            assert_eq!(operator_failure(stage), expected);
        }
    }

    #[test]
    fn only_fetch_me_gateway_statuses_are_transient() {
        for s in ["502", "503", "504"] {
            assert!(is_transient_gateway(&format!(
                "{FETCH_ME_STATUS_PREFIX}{s}"
            )));
        }
        for msg in [
            "fetch_me returned status 500",
            "fetch_me returned status 401",
            "fetch_me request failed: err 502",
            "fetch_me parse failed: eof",
        ] {
            assert!(!is_transient_gateway(msg));
        }
    }
}
