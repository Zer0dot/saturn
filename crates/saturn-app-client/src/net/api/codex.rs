use super::{api_call, api_call_unit, get, post, BASE_URL};
use crate::models::CodexStatus;

/// `None` when the runtime does not expose the routes — the sign-in is
/// self-host-only, so a 404 is the feature-detection signal, not an error.
pub async fn fetch_codex_status() -> Result<Option<CodexStatus>, String> {
    let resp = get(&format!("{BASE_URL}/auth/codex/status"))
        .send()
        .await
        .map_err(|e| format!("fetch_codex_status request failed: {e}"))?;
    if resp.status() == 404 {
        return Ok(None);
    }
    if !resp.ok() {
        return Err(format!("fetch_codex_status returned {}", resp.status()));
    }
    resp.json::<CodexStatus>()
        .await
        .map(Some)
        .map_err(|e| format!("fetch_codex_status parse failed: {e}"))
}

#[derive(serde::Deserialize)]
struct StartResponse {
    authorize_url: String,
}

/// Returns the consent URL to open; the runtime is now listening for the
/// callback. Verbose errors: a busy callback port is a 409 the user must read.
pub async fn start_codex_login() -> Result<String, String> {
    let resp: StartResponse = api_call(
        post(&format!("{BASE_URL}/auth/codex/start")),
        None,
        "start_codex_login",
        true,
    )
    .await?;
    Ok(resp.authorize_url)
}

/// `POST /auth/codex/complete {redirect_url}` — finishes a sign-in whose
/// redirect landed on this browser's own machine. Verbose: a stale or
/// declined login is a reason the user must read.
pub async fn complete_codex_login(redirect_url: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/codex/complete")),
        Some(&serde_json::json!({ "redirect_url": redirect_url })),
        "complete_codex_login",
        true,
    )
    .await
}

pub async fn logout_codex() -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/auth/codex/logout")),
        None,
        "logout_codex",
        false,
    )
    .await
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct CodexModelsRefresh {
    pub changed: bool,
    pub count: usize,
}

pub async fn refresh_codex_models() -> Result<CodexModelsRefresh, String> {
    api_call(
        post(&format!("{BASE_URL}/auth/codex/refresh-models")),
        None,
        "refresh_codex_models",
        true,
    )
    .await
}
