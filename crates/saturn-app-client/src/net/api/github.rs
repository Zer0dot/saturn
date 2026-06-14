use serde::Deserialize;

use super::{api_call_unit, get, post, BASE_URL};
use crate::models::{GithubAuthState, UserRef};

// ============================================================================
// GitHub OAuth endpoints — see docs/api/http.md → GitHub Auth
// ============================================================================

#[derive(Debug, Deserialize)]
struct GithubStatusResponse {
    configured: bool,
    connected: bool,
    github_login: Option<String>,
    github_name: Option<String>,
    scopes: Option<String>,
    connected_by: Option<UserRef>,
}

/// `GET /auth/github/status` — current GitHub connection state. Never returns
/// the access token. Translates HTTP 503 (`github_not_configured`) into
/// `GithubAuthState::NotConfigured`.
pub async fn fetch_github_status() -> Result<GithubAuthState, String> {
    let resp = get(&format!("{BASE_URL}/auth/github/status"))
        .send()
        .await
        .map_err(|e| format!("fetch_github_status request failed: {e}"))?;

    if resp.status() == 503 {
        return Ok(GithubAuthState::NotConfigured);
    }
    if !resp.ok() {
        return Err(format!(
            "fetch_github_status returned status {}",
            resp.status()
        ));
    }

    let body: GithubStatusResponse = resp
        .json()
        .await
        .map_err(|e| format!("fetch_github_status parse failed: {e}"))?;

    if !body.configured {
        return Ok(GithubAuthState::NotConfigured);
    }
    if !body.connected {
        return Ok(GithubAuthState::Disconnected);
    }
    Ok(GithubAuthState::Connected {
        login: body.github_login.unwrap_or_default(),
        name: body.github_name,
        scopes: body.scopes.unwrap_or_default(),
        connected_by: body.connected_by,
    })
}

/// `POST /auth/github/disconnect` — clears the GitHub connection. Idempotent.
pub async fn post_github_disconnect() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/github/disconnect")),
        None,
        "post_github_disconnect",
        false,
    )
    .await
}
