use super::{get, post};
use crate::models::CodexStatus;

/// `None` when the runtime does not expose the routes — the sign-in is
/// self-host-only, so a 404 is the feature-detection signal, not an error.
pub async fn fetch_codex_status() -> Result<Option<CodexStatus>, String> {
    get("auth/codex/status")
        .optional("fetch_codex_status")
        .await
}

#[derive(serde::Deserialize)]
struct StartResponse {
    authorize_url: String,
}

/// Returns the consent URL to open; the runtime is now listening for the
/// callback. Verbose errors: a busy callback port is a 409 the user must read.
pub async fn start_codex_login() -> Result<String, String> {
    post("auth/codex/start")
        .verbose()
        .json("start_codex_login")
        .await
        .map(|resp: StartResponse| resp.authorize_url)
}

/// `POST /auth/codex/complete {redirect_url}` — finishes a sign-in whose
/// redirect landed on this browser's own machine. Verbose: a stale or
/// declined login is a reason the user must read.
pub async fn complete_codex_login(redirect_url: &str) -> Result<(), String> {
    post("auth/codex/complete")
        .body(serde_json::json!({ "redirect_url": redirect_url }))
        .verbose()
        .unit("complete_codex_login")
        .await
}

pub async fn logout_codex() -> Result<(), String> {
    post("auth/codex/logout").unit("logout_codex").await
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct CodexModelsRefresh {
    pub changed: bool,
    pub count: usize,
}

pub async fn refresh_codex_models() -> Result<CodexModelsRefresh, String> {
    post("auth/codex/refresh-models")
        .verbose()
        .json("refresh_codex_models")
        .await
}
