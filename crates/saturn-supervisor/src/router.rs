//! `/c/{id}/*` to the canvas's runtime, `/c/{id}/ws` to its viz server.
//!
//! Requests are forwarded as received: the path keeps its prefix (the runtime
//! is mounted under it), Host is preserved (the runtime derives origins from
//! it) and bodies stream in both directions, so SSE is never buffered.

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::json;

use crate::canvas::{State as CanvasState, Table};
use crate::registry::{valid_id, DEFAULT_ID};

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// How long a runtime may take to answer a health poll or the socket gate.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Loopback HTTP/1 client shared by the proxy, health polls and the viz gate.
#[derive(Clone)]
pub struct Client {
    http: hyper_util::client::legacy::Client<HttpConnector, Body>,
    answer_timeout: Duration,
}

impl Default for Client {
    fn default() -> Self {
        Self::with_answer_timeout(ANSWER_TIMEOUT)
    }
}

impl Client {
    /// A client whose own questions to a runtime (health, socket gate) give
    /// up after `answer_timeout`. Proxied requests are never timed: an event
    /// stream stays open for as long as its caller does.
    pub fn with_answer_timeout(answer_timeout: Duration) -> Self {
        Self {
            http: hyper_util::client::legacy::Client::builder(TokioExecutor::new())
                .set_host(false)
                .build_http(),
            answer_timeout,
        }
    }

    /// Status of a loopback GET; `None` when nothing answered in time, so a
    /// runtime that accepts and then hangs cannot stall its caller.
    async fn get(&self, port: u16, path: &str, headers: HeaderMap) -> Option<StatusCode> {
        let mut request = Request::new(Body::empty());
        *request.uri_mut() = upstream(port, path)?;
        *request.headers_mut() = headers;
        if !request.headers().contains_key(header::HOST) {
            request.headers_mut().insert(
                header::HOST,
                HeaderValue::from_str(&format!("127.0.0.1:{port}")).ok()?,
            );
        }
        let response = tokio::time::timeout(self.answer_timeout, self.http.request(request));
        Some(response.await.ok()?.ok()?.status())
    }

    /// Status of a loopback GET, or `None` when nothing answered.
    pub async fn status(&self, port: u16, path: &str) -> Option<u16> {
        self.get(port, path, HeaderMap::new())
            .await
            .map(|status| status.as_u16())
    }
}

#[derive(Clone)]
pub struct Routes {
    pub table: Table,
    pub client: Client,
}

pub fn router(routes: Routes) -> Router {
    Router::new()
        .route("/internal/status", get(status))
        .fallback(route)
        .with_state(routes)
}

async fn status(
    State(routes): State<Routes>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    if !peer.ip().is_loopback() {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    let canvases: Vec<_> = routes
        .table
        .read()
        .unwrap()
        .iter()
        .map(|(id, canvas)| {
            json!({
                "id": id,
                "state": canvas.state.as_str(),
                "api_port": canvas.api_port,
                "viz_port": canvas.viz_port,
                "restarts": canvas.restarts,
            })
        })
        .collect();
    axum::Json(canvases).into_response()
}

/// `/c/{id}` and what follows it (empty, or starting with `/`).
pub fn split(path: &str) -> Option<(&str, &str)> {
    let after = path.strip_prefix("/c/")?;
    let (id, rest) = after.split_at(after.find('/').unwrap_or(after.len()));
    valid_id(id).then_some((id, rest))
}

async fn route(State(routes): State<Routes>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let Some((id, rest)) = split(&path) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    if id == DEFAULT_ID {
        // The default canvas lives at the root; one leading slash, so the
        // target can never be read as another host.
        let mut location = format!("/{}", rest.trim_start_matches('/'));
        if let Some(query) = request.uri().query() {
            location = format!("{location}?{query}");
        }
        return match HeaderValue::from_str(&location) {
            Ok(location) => (
                StatusCode::PERMANENT_REDIRECT,
                [(header::LOCATION, location)],
            )
                .into_response(),
            Err(_) => error(StatusCode::BAD_REQUEST, "bad_request"),
        };
    }
    let Some(canvas) = routes.table.read().unwrap().get(id).cloned() else {
        return error(StatusCode::NOT_FOUND, "unknown_canvas");
    };
    if canvas.state != CanvasState::Ready {
        return unavailable();
    }
    if rest != "/ws" {
        return forward(&routes.client, request, canvas.api_port, &path).await;
    }
    // The viz server knows nothing of canvases: this canvas's own runtime,
    // and no other, decides whether the caller may open the socket. It asks
    // for a login and membership, not the operator grant, whose cookie a
    // browser does not send on this path. Fly carries its transit proof in
    // fly-replay-src; the child runtime still verifies it before admission.
    let mut gate = HeaderMap::new();
    for (name, value) in request.headers() {
        let name_str = name.as_str();
        if matches!(name_str, "cookie" | "origin" | "host" | "fly-replay-src")
            || name_str.starts_with("sec-fetch-")
            || name_str.starts_with("x-saturn-")
        {
            gate.append(name.clone(), value.clone());
        }
    }
    match routes
        .client
        .get(
            canvas.api_port,
            &format!("/c/{id}/api/v1/canvas/access"),
            gate,
        )
        .await
    {
        Some(status) if status.is_success() => {
            forward(&routes.client, request, canvas.viz_port, "/ws").await
        }
        Some(status) => error(status, "canvas_access_denied"),
        None => unavailable(),
    }
}

fn upstream(port: u16, path_and_query: &str) -> Option<Uri> {
    format!("http://127.0.0.1:{port}{path_and_query}")
        .parse()
        .ok()
}

fn wants_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|token| HeaderName::from_bytes(token.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

async fn forward(client: &Client, mut request: Request, port: u16, path: &str) -> Response {
    let target = match request.uri().query() {
        Some(query) => upstream(port, &format!("{path}?{query}")),
        None => upstream(port, path),
    };
    let Some(target) = target else {
        return error(StatusCode::BAD_REQUEST, "bad_request");
    };
    let upgrade = wants_upgrade(request.headers());
    let downstream = upgrade.then(|| hyper::upgrade::on(&mut request));
    *request.uri_mut() = target;
    *request.version_mut() = Version::HTTP_11;
    if !upgrade {
        strip_hop_by_hop(request.headers_mut());
    }
    if request.method() == Method::CONNECT {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    let mut response = match client.http.request(request).await {
        Ok(response) => response,
        Err(cause) => {
            tracing::debug!(%cause, port, "canvas upstream did not answer");
            return unavailable();
        }
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(downstream) = downstream else {
            return error(StatusCode::BAD_GATEWAY, "bad_gateway");
        };
        let upstream = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            if let (Ok(downstream), Ok(upstream)) = tokio::join!(downstream, upstream) {
                let _ = tokio::io::copy_bidirectional(
                    &mut TokioIo::new(downstream),
                    &mut TokioIo::new(upstream),
                )
                .await;
            }
        });
        let (parts, _) = response.into_parts();
        return Response::from_parts(parts, Body::empty());
    }
    strip_hop_by_hop(response.headers_mut());
    response.map(Body::new)
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, axum::Json(json!({ "error": code }))).into_response()
}

fn unavailable() -> Response {
    let mut response = error(StatusCode::SERVICE_UNAVAILABLE, "canvas_not_ready");
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_well_formed_canvas_prefix_splits() {
        assert_eq!(split("/c/abc"), Some(("abc", "")));
        assert_eq!(split("/c/abc/"), Some(("abc", "/")));
        assert_eq!(split("/c/a_b-9/api/v1/me"), Some(("a_b-9", "/api/v1/me")));
        for path in [
            "/",
            "/c",
            "/c/",
            "/c//x",
            "/cx/abc",
            "/c/a.b/x",
            "/c/a%2Fb",
            "/api/v1/me",
        ] {
            assert_eq!(split(path), None, "{path}");
        }
        assert_eq!(split(&format!("/c/{}", "a".repeat(65))), None);
    }

    #[test]
    fn upgrade_needs_both_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        assert!(!wants_upgrade(&headers));
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        assert!(wants_upgrade(&headers));
        strip_hop_by_hop(&mut headers);
        assert!(headers.is_empty());
    }
}
