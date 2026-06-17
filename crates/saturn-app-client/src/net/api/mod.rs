use gloo_net::http::RequestBuilder;
use serde::de::DeserializeOwned;
use web_sys::RequestCredentials;

mod agents;
mod auth;
mod backup;
mod callbacks;
mod dispatcher;
mod files;
mod github;
mod graph;
mod integrations;
mod messages;
mod provider_keys;
mod settings;

// Glob re-exports keep every `net::api::*` path stable across the split. Some
// response types (e.g. `DispatcherStatus`) are reached only through the public
// fns that return them; the globs preserve their bare paths without tripping
// the bin-crate `unused_imports` lint that per-name re-exports would.
pub use agents::*;
pub use auth::*;
pub use backup::*;
pub use callbacks::*;
pub use dispatcher::*;
pub use files::*;
pub use github::*;
pub use graph::*;
pub use integrations::*;
pub use messages::*;
pub use provider_keys::*;
pub use settings::*;

pub const BASE_URL: &str = "/api/v1";

// Credential-aware request constructors. Every API call must go through these
// so the Saturn session cookie is sent with every request — Saturn gates all
// non-/login endpoints behind cookie auth and CORS is configured with
// allow_credentials: true. Never call `gloo_net::http::Request::*` directly.
//
// The bodies below use the fully-qualified path to avoid name collision with
// these wrappers themselves (and to immunize them from a future blanket
// search-and-replace pass).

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

// Most JSON endpoints share four failure modes — body serialize, network send,
// non-2xx status, response parse — each needing a distinctly-prefixed error so
// the message points at the failing layer. These helpers fold that chain into
// one call while preserving per-endpoint name prefixes and the two error-body
// formats Saturn speaks (status-only vs status + response text).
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

/// Errors specific to auth-flow endpoints (`/login`, `/logout`, `/me`, `/users`).
/// Other API functions still return `Result<T, String>` for now.
#[derive(Debug, Clone)]
pub enum AuthError {
    /// 401 — no valid session cookie. The visualizer should bounce to login.
    Unauthorized,
    /// 400 from `/login` with code `invalid_display_name`.
    InvalidDisplayName(String),
    /// Network failure, JSON parse error, or unexpected status.
    Network(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Unauthorized => write!(f, "not logged in"),
            AuthError::InvalidDisplayName(msg) => write!(f, "{msg}"),
            AuthError::Network(msg) => write!(f, "{msg}"),
        }
    }
}
