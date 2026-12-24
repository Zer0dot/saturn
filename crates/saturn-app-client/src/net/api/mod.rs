use std::fmt::Display;
use std::future::Future;
use std::ops::RangeInclusive;

use futures_util::future::{select, Either};
use gloo_net::http::{Request, RequestBuilder, Response};
use gloo_timers::future::TimeoutFuture;
use serde::{de::DeserializeOwned, Deserialize};
use web_sys::RequestCredentials;

mod agents;
mod auth;
#[cfg(feature = "ui-production")]
mod backup;
mod callbacks;
#[cfg(feature = "ui-production")]
mod canvases;
mod codex;
mod dispatcher;
mod events;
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
#[cfg(feature = "ui-production")]
pub use backup::*;
pub use callbacks::*;
#[cfg(feature = "ui-production")]
pub use canvases::*;
pub use codex::*;
pub use dispatcher::*;
pub use events::*;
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

/// `None` when the request is still unanswered after 10 s.
pub async fn with_timeout<T>(request: impl Future<Output = T>) -> Option<T> {
    match select(Box::pin(request), TimeoutFuture::new(10_000)).await {
        Either::Left((answer, _)) => Some(answer),
        Either::Right(_) => None,
    }
}

fn url(path: impl Display) -> String {
    format!("{BASE_URL}/{path}")
}

fn get(path: impl Display) -> Call {
    Call::new(Request::get(&url(path)))
}

fn post(path: impl Display) -> Call {
    Call::new(Request::post(&url(path)))
}

fn put(path: impl Display) -> Call {
    Call::new(Request::put(&url(path)))
}

fn delete(path: impl Display) -> Call {
    Call::new(Request::delete(&url(path)))
}

/// One REST request. `new` attaches the session cookie, which Saturn requires
/// on every endpoint but `/login`; never send a bare `gloo_net` request.
struct Call {
    req: RequestBuilder,
    body: Option<serde_json::Value>,
    accept: RangeInclusive<u16>,
    verbose: bool,
}

impl Call {
    fn new(req: RequestBuilder) -> Self {
        Self {
            req: req.credentials(RequestCredentials::Include),
            body: None,
            accept: 200..=299,
            verbose: false,
        }
    }

    fn body(self, body: serde_json::Value) -> Self {
        Self {
            body: Some(body),
            ..self
        }
    }

    /// Statuses that succeed; every other status is a rejection.
    fn accept(self, accept: RangeInclusive<u16>) -> Self {
        Self { accept, ..self }
    }

    /// Rejection text carries the response body, where the wire code lives.
    fn verbose(self) -> Self {
        Self {
            verbose: true,
            ..self
        }
    }

    fn map(self, f: impl FnOnce(RequestBuilder) -> RequestBuilder) -> Self {
        Self {
            req: f(self.req),
            ..self
        }
    }

    async fn send(self, name: &str) -> Result<Response, ApiError> {
        let sent = match self.body {
            Some(body) => {
                let req = self.req.json(&body).map_err(|e| {
                    ApiError::new(Stage::Build, format!("{name} serialize failed: {e}"))
                })?;
                req.send().await
            }
            None => self.req.send().await,
        };
        let resp =
            sent.map_err(|e| ApiError::new(Stage::Send, format!("{name} request failed: {e}")))?;
        let status = resp.status();
        if self.accept.contains(&status) {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        Err(rejection(name, status, text, self.verbose))
    }

    /// The response status; `None` when the request was never answered.
    async fn status(self) -> Option<u16> {
        let sent = self.accept(0..=u16::MAX).send("").await;
        sent.ok().map(|resp| resp.status())
    }

    async fn json<T: DeserializeOwned, E: From<ApiError>>(self, name: &str) -> Result<T, E> {
        let resp = self.send(name).await?;
        resp.json()
            .await
            .map_err(|e| ApiError::new(Stage::Decode, format!("{name} parse failed: {e}")).into())
    }

    async fn unit<E: From<ApiError>>(self, name: &str) -> Result<(), E> {
        self.send(name).await?;
        Ok(())
    }

    async fn optional<T: DeserializeOwned>(self, name: &str) -> Result<Option<T>, String> {
        let result = self.json::<T, ApiError>(name).await;
        result.map(Some).or_else(|e| absent(name, e))
    }
}

fn rejection(name: &str, status: u16, text: String, verbose: bool) -> ApiError {
    let message = if verbose {
        format!("{name} returned {status}: {text}")
    } else {
        format!("{name} returned status {status}")
    };
    ApiError {
        stage: Stage::Status(status),
        text,
        message,
    }
}

/// A 404 (route absent on this runtime) reads as `None`.
fn absent<T>(name: &str, e: ApiError) -> Result<Option<T>, String> {
    match e.status() {
        Some(404) => Ok(None),
        Some(status) => Err(format!("{name} returned {status}")),
        None => Err(e.into()),
    }
}

/// A failed `Call`; `message` is the `{name} …` text callers match on.
struct ApiError {
    stage: Stage,
    /// Body of a rejected response.
    text: String,
    message: String,
}

#[derive(Clone, Copy)]
enum Stage {
    Build,
    Send,
    Status(u16),
    Decode,
}

impl ApiError {
    fn new(stage: Stage, message: String) -> Self {
        Self {
            stage,
            text: String::new(),
            message,
        }
    }

    fn status(&self) -> Option<u16> {
        match self.stage {
            Stage::Status(status) => Some(status),
            _ => None,
        }
    }

    fn body(&self) -> Option<ErrorBody> {
        serde_json::from_str(&self.text).ok()
    }

    fn code(&self) -> String {
        wire_code(&self.text)
    }
}

/// A rejection body's string `code`, read apart from its other fields; or "".
fn wire_code(text: &str) -> String {
    let body: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    body["code"].as_str().unwrap_or_default().to_owned()
}

impl From<ApiError> for String {
    fn from(e: ApiError) -> Self {
        e.message
    }
}

/// A rejection's JSON body; any field may be absent.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ErrorBody {
    error: String,
    code: String,
    name: Option<String>,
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

impl From<ApiError> for AuthError {
    fn from(e: ApiError) -> Self {
        if e.status() == Some(401) {
            AuthError::Unauthorized
        } else {
            AuthError::Network(e.into())
        }
    }
}

impl Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::Unauthorized => write!(f, "not logged in"),
            AuthError::InvalidDisplayName(msg) => write!(f, "{msg}"),
            AuthError::NameExists(name) => write!(f, "a user named '{name}' already exists"),
            AuthError::Network(msg) => write!(f, "{msg}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejection_text_is_the_wire_contract_callers_match() {
        let body = r#"{"error":"bad","code":"x"}"#;
        for (verbose, expected) in [
            (false, "save_authorization returned status 409"),
            (
                true,
                r#"save_authorization returned 409: {"error":"bad","code":"x"}"#,
            ),
        ] {
            let e = rejection("save_authorization", 409, body.into(), verbose);
            assert_eq!(e.status(), Some(409));
            assert_eq!(e.code(), "x");
            assert_eq!(String::from(e), expected);
        }
        assert_eq!(
            absent::<()>("n", rejection("n", 404, "".into(), true)),
            Ok(None)
        );
        assert_eq!(
            absent::<()>("n", rejection("n", 500, "".into(), true)),
            Err("n returned 500".into())
        );
        let failed = ApiError::new(Stage::Send, "n request failed: down".into());
        assert_eq!(failed.status(), None);
        assert_eq!(
            absent::<()>("n", failed),
            Err("n request failed: down".into())
        );
    }

    #[test]
    fn only_a_401_ends_an_auth_call_as_unauthorized() {
        for (e, expected) in [
            (rejection("x", 401, "".into(), false), None),
            (
                rejection("x", 403, "".into(), false),
                Some("x returned status 403"),
            ),
            (
                rejection("x", 500, "".into(), false),
                Some("x returned status 500"),
            ),
            (
                ApiError::new(Stage::Send, "x request failed: e".into()),
                Some("x request failed: e"),
            ),
            (
                ApiError::new(Stage::Decode, "x parse failed: e".into()),
                Some("x parse failed: e"),
            ),
        ] {
            match (AuthError::from(e), expected) {
                (AuthError::Unauthorized, None) => {}
                (AuthError::Network(msg), Some(expected)) => assert_eq!(msg, expected),
                (other, expected) => panic!("{other:?} for {expected:?}"),
            }
        }
    }

    #[test]
    fn wire_code_reads_only_a_string_code() {
        for (text, code) in [
            (
                r#"{"code":"canvas_limit","error":null,"name":7}"#,
                "canvas_limit",
            ),
            (
                r#"{"error":"x","code":"name_exists","name":"Ada"}"#,
                "name_exists",
            ),
            (r#"{"code":5}"#, ""),
            (r#"{"error":"x"}"#, ""),
            ("Bad Gateway", ""),
            ("", ""),
        ] {
            assert_eq!(wire_code(text), code, "{text}");
        }
        let e = rejection("x", 409, r#"{"error":"taken","name":"Ada"}"#.into(), false);
        let body = e.body().unwrap();
        assert_eq!((body.error.as_str(), body.code.as_str()), ("taken", ""));
        assert_eq!(body.name.as_deref(), Some("Ada"));
        assert!(rejection("x", 502, "Bad Gateway".into(), false)
            .body()
            .is_none());
    }
}
