//! `/c/{id}/*` to the canvas's runtime, `/c/{id}/ws` to its viz server.
//!
//! Requests are forwarded as received: the path keeps its prefix (the runtime
//! is mounted under it), Host is preserved (the runtime derives origins from
//! it) and bodies stream in both directions, so SSE is never buffered.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::json;
use tokio::sync::{watch, OwnedRwLockReadGuard, Semaphore};

use crate::canvas::{until_stopped, State as CanvasState, Table};
use crate::registry::{self, valid_id, DEFAULT_ID};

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
const RETIREMENT_CHECK_TIMEOUT: Duration = Duration::from_millis(500);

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
        Some(self.response(port, path, headers).await?.status())
    }

    async fn response(
        &self,
        port: u16,
        path: &str,
        headers: HeaderMap,
    ) -> Option<axum::http::Response<Incoming>> {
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
        response.await.ok()?.ok()
    }

    /// A successful SPA fallback isn't a runtime health response.
    pub async fn healthy(&self, port: u16, path: &str) -> bool {
        let Some(reply) = self.response(port, path, HeaderMap::new()).await else {
            return false;
        };
        if reply.status() != StatusCode::OK {
            return false;
        }
        let bytes = axum::body::to_bytes(Body::new(reply.into_body()), 2);
        tokio::time::timeout(self.answer_timeout, bytes)
            .await
            .is_ok_and(|result| result.is_ok_and(|body| body == "ok"))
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
    pub store: PathBuf,
}

#[derive(Clone)]
struct Proxy {
    routes: Routes,
    checks: Arc<Semaphore>,
}

pub async fn serve(listener: tokio::net::TcpListener, routes: Routes) -> io::Result<()> {
    axum::serve(
        listener,
        router(routes).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
}

pub fn router(routes: Routes) -> Router {
    Router::new()
        .route("/internal/status", get(status))
        .fallback(route)
        .with_state(Proxy {
            routes,
            // Never queue unbounded SQLite opens/checks in the blocking pool.
            checks: Arc::new(Semaphore::new(32)),
        })
}

impl Proxy {
    async fn check_retirement(&self, id: &str) -> Result<(), Response> {
        let Ok(permit) = self.checks.clone().try_acquire_owned() else {
            return Err(unavailable());
        };
        let id = id.to_owned();
        let store = self.routes.store.clone();
        let check = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            registry::retired(&store, &id)
        });
        match tokio::time::timeout(RETIREMENT_CHECK_TIMEOUT, check).await {
            Ok(Ok(Ok(false))) => Ok(()),
            Ok(Ok(Ok(true))) => Err((
                StatusCode::GONE,
                axum::Json(json!({ "code": "canvas_retired", "error": "canvas_retired" })),
            )
                .into_response()),
            failure => {
                tracing::debug!(?failure, "canvas retirement check failed closed");
                Err(unavailable())
            }
        }
    }
}

async fn status(
    State(proxy): State<Proxy>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    if !peer.ip().is_loopback() {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    let canvases: Vec<_> = proxy
        .routes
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

async fn route(State(proxy): State<Proxy>, request: Request) -> Response {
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
    if let Err(response) = proxy.check_retirement(id).await {
        return response;
    }
    let routes = &proxy.routes;
    let Some(canvas) = routes.table.read().unwrap().get(id).cloned() else {
        return error(StatusCode::NOT_FOUND, "unknown_canvas");
    };
    let Ok(forwarding) = canvas.forwarding.try_read_owned() else {
        return unavailable();
    };
    if canvas.state != CanvasState::Ready || *canvas.stopped.borrow() {
        return unavailable();
    }
    if rest != "/ws" {
        return forward(
            &routes.client,
            request,
            canvas.api_port,
            &path,
            canvas.stopped,
            forwarding,
        )
        .await;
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
    let access_path = format!("/c/{id}/api/v1/canvas/access");
    let gate = tokio::select! {
        biased;
        _ = until_stopped(canvas.stopped.clone()) => None,
        status = routes.client.get(canvas.api_port, &access_path, gate) => status,
    };
    // Retirement may have committed while the runtime was answering the gate.
    if let Err(response) = proxy.check_retirement(id).await {
        return response;
    }
    match gate {
        Some(status) if status.is_success() => {
            forward(
                &routes.client,
                request,
                canvas.viz_port,
                "/ws",
                canvas.stopped,
                forwarding,
            )
            .await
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

async fn forward(
    client: &Client,
    mut request: Request,
    port: u16,
    path: &str,
    stopped: watch::Receiver<bool>,
    forwarding: OwnedRwLockReadGuard<()>,
) -> Response {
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
    let response = tokio::select! {
        biased;
        _ = until_stopped(stopped.clone()) => return unavailable(),
        result = client.http.request(request) => result,
    };
    let mut response = match response {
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
            let _forwarding = forwarding;
            let relay = async {
                if let (Ok(downstream), Ok(upstream)) = tokio::join!(downstream, upstream) {
                    let _ = tokio::io::copy_bidirectional(
                        &mut TokioIo::new(downstream),
                        &mut TokioIo::new(upstream),
                    )
                    .await;
                }
            };
            tokio::select! {
                biased;
                _ = until_stopped(stopped) => {},
                _ = relay => {},
            }
        });
        let (parts, _) = response.into_parts();
        return Response::from_parts(parts, Body::empty());
    }
    strip_hop_by_hop(response.headers_mut());
    response.map(|upstream| {
        Body::new(ProxyBody {
            upstream: Some(upstream),
            stopped: Box::pin(until_stopped(stopped)),
            _forwarding: forwarding,
        })
    })
}

/// A body already handed to Hyper (including idle SSE) must wake and drop its
/// upstream as soon as the supervisor signals the canvas's stop.
struct ProxyBody {
    upstream: Option<Incoming>,
    stopped: Pin<Box<dyn Future<Output = ()> + Send + Sync>>,
    _forwarding: OwnedRwLockReadGuard<()>,
}

impl hyper::body::Body for ProxyBody {
    type Data = axum::body::Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.upstream.is_none() {
            return Poll::Ready(None);
        }
        if self.stopped.as_mut().poll(cx).is_ready() {
            self.upstream = None;
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "canvas stopped",
            )
            .into())));
        }
        Pin::new(self.upstream.as_mut().unwrap())
            .poll_frame(cx)
            .map(|frame| frame.map(|result| result.map_err(Into::into)))
    }

    fn is_end_stream(&self) -> bool {
        self.upstream
            .as_ref()
            .is_none_or(hyper::body::Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.upstream
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), hyper::body::Body::size_hint)
    }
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
