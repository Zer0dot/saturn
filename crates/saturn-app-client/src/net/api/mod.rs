use gloo_net::http::RequestBuilder;
use serde::de::DeserializeOwned;
use web_sys::RequestCredentials;

mod agents;
mod auth;
mod backup;
mod callbacks;
#[cfg(feature = "ui-production")]
mod canvases;
mod codex;
mod dispatcher;
mod files;
mod github;
mod graph;
mod history;
mod history_sync;
mod host_grants;
mod integrations;
mod invites;
#[cfg(feature = "ui-production")]
mod members;
mod messages;
mod provider_keys;
mod rtk;
mod settings;
mod skills;
mod web_search;
#[cfg(feature = "ui-production")]
mod work;

// Glob re-exports avoid the bin-crate unused_imports lint per-name re-exports trip.
pub use agents::*;
pub use auth::*;
pub use backup::*;
pub use callbacks::*;
#[cfg(feature = "ui-production")]
pub use canvases::*;
pub use codex::*;
pub use dispatcher::*;
pub use files::*;
pub use github::*;
pub use graph::*;
pub use history::*;
pub use history_sync::*;
pub use host_grants::*;
pub use integrations::*;
pub use invites::*;
#[cfg(feature = "ui-production")]
pub use members::*;
pub use messages::*;
pub use provider_keys::*;
pub use rtk::*;
pub use settings::*;
pub use skills::*;
pub use web_search::*;
#[cfg(feature = "ui-production")]
pub use work::*;

/// Displays as `{prefix}/api/v1`, so every request stays inside this canvas.
pub const BASE_URL: saturn_app_client::canvas::ApiBase = saturn_app_client::canvas::ApiBase;

// All API calls must go through these, not gloo_net::http::Request::* directly,
// so the session cookie is sent (Saturn gates all non-/login endpoints on it).

pub(super) fn get(url: &str) -> RequestBuilder {
    gloo_net::http::Request::get(url).credentials(RequestCredentials::Include)
}

pub(super) fn post(url: &str) -> RequestBuilder {
    gloo_net::http::Request::post(url).credentials(RequestCredentials::Include)
}

pub(super) fn put(url: &str) -> RequestBuilder {
    gloo_net::http::Request::put(url).credentials(RequestCredentials::Include)
}

pub(super) fn delete(url: &str) -> RequestBuilder {
    gloo_net::http::Request::delete(url).credentials(RequestCredentials::Include)
}

// Shared JSON-call helpers: one prefixed error per failure layer (serialize,
// send, non-2xx, parse); `verbose_error` includes the response body text.
pub(super) async fn api_send(
    req: RequestBuilder,
    body: Option<&serde_json::Value>,
    name: &str,
    verbose_error: bool,
) -> Result<gloo_net::http::Response, String> {
    let resp = match body {
        Some(b) => {
            req.json(b)
                .map_err(|e| format!("{name} serialize failed: {e}"))?
                .send()
                .await
        }
        None => req.send().await,
    }
    .map_err(|e| format!("{name} request failed: {e}"))?;

    if !resp.ok() {
        let status = resp.status();
        if verbose_error {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("{name} returned {status}: {text}"));
        }
        return Err(format!("{name} returned status {status}"));
    }
    Ok(resp)
}

pub(super) async fn api_call<T: DeserializeOwned>(
    req: RequestBuilder,
    body: Option<&serde_json::Value>,
    name: &str,
    verbose_error: bool,
) -> Result<T, String> {
    let resp = api_send(req, body, name, verbose_error).await?;
    resp.json::<T>()
        .await
        .map_err(|e| format!("{name} parse failed: {e}"))
}

pub(super) async fn api_call_unit(
    req: RequestBuilder,
    body: Option<&serde_json::Value>,
    name: &str,
    verbose_error: bool,
) -> Result<(), String> {
    api_send(req, body, name, verbose_error).await.map(|_| ())
}

/// GET where a 404 (route absent on this runtime) reads as `None`.
pub(super) async fn api_get_optional<T: DeserializeOwned>(
    url: &str,
    name: &str,
) -> Result<Option<T>, String> {
    let resp = get(url)
        .send()
        .await
        .map_err(|e| format!("{name} request failed: {e}"))?;
    if resp.status() == 404 {
        return Ok(None);
    }
    if !resp.ok() {
        return Err(format!("{name} returned {}", resp.status()));
    }
    resp.json::<T>()
        .await
        .map(Some)
        .map_err(|e| format!("{name} parse failed: {e}"))
}

/// Errors for auth-flow endpoints (`/login`, `/logout`, `/me`, `/users`).
#[derive(Debug, Clone)]
pub enum AuthError {
    /// 401 — no valid session cookie; bounce to login.
    Unauthorized,
    /// 400/409 from `/login` or a rename: the server's user-readable reason.
    InvalidDisplayName(String),
    /// 409 `name_exists` from `/login` (open auth): the taken name, so the
    /// form can offer "log in as X?" and re-post with `existing: true`.
    NameExists(String),
    /// Network failure, JSON parse error, or unexpected status.
    Network(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Unauthorized => write!(f, "not logged in"),
            AuthError::InvalidDisplayName(msg) => write!(f, "{msg}"),
            AuthError::NameExists(name) => write!(f, "a user named '{name}' already exists"),
            AuthError::Network(msg) => write!(f, "{msg}"),
        }
    }
}
