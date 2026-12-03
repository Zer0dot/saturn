//! Self-host previews served on private `app-<id>.localhost` origins.
//! Saturn owns every `*.localhost` Host: a ticket from the authenticated
//! viewer route becomes a host-only cookie that gates a plain reverse proxy.
use super::DemoRegistry;
use crate::config::Config;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum_extra::extract::cookie::{Cookie, Key, SameSite, SignedCookieJar};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

pub(crate) const COOKIE: &str = "saturn_app";
pub(crate) const ENTER_PATH: &str = "/__saturn/enter";
const TICKET_TTL: Duration = Duration::from_secs(60);
const COOKIE_TTL_SECS: i64 = 12 * 60 * 60;
const MAX_TICKETS: usize = 256;
const MAX_REQUEST_BODY: usize = 32 * 1024 * 1024;
/// External script origins an app may load; mirrors the artifact allow-list.
pub const SCRIPT_CDNS: [&str; 5] = [
    "https://cdnjs.cloudflare.com",
    "https://cdn.jsdelivr.net/npm/",
    "https://unpkg.com",
    "https://cdn.tailwindcss.com",
    "https://code.jquery.com",
];
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub(crate) struct Ticket {
    app: String,
    expires: Instant,
}

pub(crate) type Tickets = std::collections::HashMap<[u8; 32], Ticket>;

fn ticket_key(ticket: &str) -> [u8; 32] {
    Sha256::digest(ticket.as_bytes()).into()
}

/// Runtimes that may serve app origins; each view also needs a loopback Host.
pub fn enabled(config: &Config) -> bool {
    (config.selfhost.native || config.selfhost.managed_vm) && config.api.path_prefix.is_empty()
}

impl DemoRegistry {
    /// Records whether this runtime serves previews on private app origins.
    pub fn set_private_origins(&self, on: bool) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .private_origins = on;
    }

    pub(crate) fn private_origins(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .private_origins
    }

    /// One-time ticket for a running app, evicting the oldest when full.
    pub(crate) fn mint_ticket(&self, app: &str) -> Option<String> {
        let mut data = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if !data.targets.contains_key(app) {
            return None;
        }
        let now = Instant::now();
        data.tickets.retain(|_, ticket| ticket.expires > now);
        if data.tickets.len() >= MAX_TICKETS {
            let oldest = data
                .tickets
                .iter()
                .min_by_key(|(_, ticket)| ticket.expires)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                data.tickets.remove(&oldest);
            }
        }
        let ticket = hex::encode(rand::random::<[u8; 32]>());
        data.tickets.insert(
            ticket_key(&ticket),
            Ticket {
                app: app.into(),
                expires: now + TICKET_TTL,
            },
        );
        Some(ticket)
    }

    /// Consumes the ticket whatever the outcome, so it is never replayable.
    pub(crate) fn redeem_ticket(&self, app: &str, ticket: &str) -> bool {
        let mut data = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = data.tickets.remove(&ticket_key(ticket)) else {
            return false;
        };
        entry.app == app && entry.expires > Instant::now() && data.targets.contains_key(app)
    }

    #[cfg(test)]
    pub(crate) fn expire_tickets(&self) {
        let past = Instant::now() - Duration::from_secs(1);
        for ticket in self.0.lock().unwrap().tickets.values_mut() {
            ticket.expires = past;
        }
    }
}

/// Classification of a request Host for the app-origin gate.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AppHost {
    /// Not under `.localhost`: Saturn's own routes handle it.
    Saturn,
    /// Under `.localhost` but not a canonical app host: always refused.
    Invalid,
    App {
        id: String,
        port: Option<u16>,
    },
}

fn split_port(host: &str) -> Option<(&str, Option<u16>)> {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((name, Some(port.parse().ok()?)))
        }
        Some(_) => None,
        None => Some((host, None)),
    }
}

fn localhost_name(raw: &[u8]) -> bool {
    let name = raw.split(|b| *b == b':').next().unwrap_or_default();
    let name = name.strip_suffix(b".").unwrap_or(name);
    name.to_ascii_lowercase().ends_with(b".localhost")
}

pub(crate) fn classify(headers: &HeaderMap) -> AppHost {
    let values: Vec<_> = headers.get_all(header::HOST).iter().collect();
    if !values.iter().any(|raw| localhost_name(raw.as_bytes())) {
        return AppHost::Saturn;
    }
    let ([_], Ok(host)) = (values.as_slice(), values[0].to_str()) else {
        return AppHost::Invalid;
    };
    let Some((name, port)) = split_port(host) else {
        return AppHost::Invalid;
    };
    let Some(id) = name
        .strip_suffix(".localhost")
        .and_then(|label| label.strip_prefix("app-"))
    else {
        return AppHost::Invalid;
    };
    match uuid::Uuid::parse_str(id) {
        Ok(uuid) if uuid.hyphenated().to_string() == id => AppHost::App {
            id: id.into(),
            port,
        },
        _ => AppHost::Invalid,
    }
}

/// `http://app-<id>.localhost[:port]` for a loopback Saturn Host, else `None`.
pub(crate) fn app_origin_for(headers: &HeaderMap, id: &str) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let (name, port) = if let Some(rest) = host.strip_prefix("[::1]") {
        match rest.strip_prefix(':') {
            Some(port) => ("[::1]", Some(port.parse::<u16>().ok()?)),
            None if rest.is_empty() => ("[::1]", None),
            None => return None,
        }
    } else {
        split_port(host)?
    };
    if !matches!(name, "localhost" | "127.0.0.1" | "[::1]") {
        return None;
    }
    Some(match port {
        Some(port) => format!("http://app-{id}.localhost:{port}"),
        None => format!("http://app-{id}.localhost"),
    })
}

fn saturn_origins(port: Option<u16>) -> String {
    let port = port.map(|p| format!(":{p}")).unwrap_or_default();
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .map(|host| format!("http://{host}{port}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The policy every app-origin response carries, replacing the app's own.
pub(crate) fn content_security_policy(id: &str, port: Option<u16>) -> String {
    let cdns = SCRIPT_CDNS.join(" ");
    let own = match port {
        Some(port) => format!("app-{id}.localhost:{port}"),
        None => format!("app-{id}.localhost"),
    };
    format!(
        "default-src 'self'; \
         script-src 'self' 'unsafe-inline' {cdns}; \
         style-src 'self' 'unsafe-inline' {cdns} https://fonts.googleapis.com; \
         font-src 'self' data: https://fonts.gstatic.com {cdns}; \
         img-src 'self' data: blob: https:; \
         media-src 'self' data: blob:; \
         connect-src 'self' ws://{own}; \
         worker-src 'self' blob:; \
         object-src 'none'; base-uri 'self'; form-action 'self'; \
         frame-ancestors {}",
        saturn_origins(port)
    )
}

#[derive(Serialize, Deserialize)]
struct Grant {
    app: String,
    exp: i64,
}

/// Signs grants with a key derived for this purpose only, so no Saturn cookie
/// signature is ever valid as a grant or the reverse.
pub(crate) fn grant_key(session: &Key) -> Key {
    let mut hasher = sha2::Sha512::new();
    hasher.update(b"saturn-app-origin-grant\0");
    hasher.update(session.master());
    Key::from(&hasher.finalize())
}

fn authorized(key: &Key, headers: &HeaderMap, id: &str) -> bool {
    let jar = SignedCookieJar::from_headers(headers, key.clone());
    jar.get(COOKIE)
        .and_then(|cookie| serde_json::from_str::<Grant>(cookie.value()).ok())
        .is_some_and(|grant| grant.app == id && grant.exp > chrono::Utc::now().timestamp())
}

fn page(status: StatusCode, body: &'static str) -> Response {
    (
        status,
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; frame-ancestors 'none'",
            ),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(body),
    )
        .into_response()
}

fn denied() -> Response {
    page(
        StatusCode::FORBIDDEN,
        "<!doctype html><title>Preview locked</title>\
         <p>This app preview is private. Open it again from Saturn.</p>",
    )
}

fn gone() -> Response {
    page(
        StatusCode::NOT_FOUND,
        "<!doctype html><title>Preview stopped</title><p>This app is no longer running.</p>",
    )
}

pub(crate) async fn gate(
    registry: &DemoRegistry,
    key: Option<&Key>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    match classify(req.headers()) {
        AppHost::Saturn => next.run(req).await,
        AppHost::Invalid => StatusCode::NOT_FOUND.into_response(),
        AppHost::App { id, port } => serve(registry, key, id, port, req).await,
    }
}

/// Serves an `app-<id>.localhost` request; never reaches Saturn's API.
async fn serve(
    registry: &DemoRegistry,
    key: Option<&Key>,
    id: String,
    port: Option<u16>,
    req: Request,
) -> Response {
    let Some(key) = key.map(grant_key) else {
        return gone();
    };
    let key = &key;
    if req.uri().path() == ENTER_PATH {
        return enter(registry, key, &id, &req);
    }
    if !authorized(key, req.headers(), &id) {
        return denied();
    }
    // A service worker could answer later loads without Saturn's headers.
    if req.headers().contains_key("service-worker") {
        return error_status(
            StatusCode::FORBIDDEN,
            "Service workers are not allowed in previews.",
        );
    }
    let Some(target) = registry.target(&id) else {
        return gone();
    };
    let mut response = proxy(&target, req).await.unwrap_or_else(|| {
        error_status(
            StatusCode::BAD_GATEWAY,
            "The app did not answer this request.",
        )
    });
    secure_response(response.headers_mut(), &id, port);
    response
}

fn error_status(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        message,
    )
        .into_response()
}

fn enter(registry: &DemoRegistry, key: &Key, id: &str, req: &Request) -> Response {
    let ticket = url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
        .find(|(name, _)| name == "ticket")
        .map(|(_, value)| value.into_owned());
    let valid = req.method() == Method::GET
        && ticket.is_some_and(|ticket| registry.redeem_ticket(id, &ticket));
    if !valid {
        return denied();
    }
    let grant = Grant {
        app: id.into(),
        exp: chrono::Utc::now().timestamp() + COOKIE_TTL_SECS,
    };
    let cookie = Cookie::build((COOKIE, serde_json::to_string(&grant).expect("grant")))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path("/")
        .max_age(cookie::time::Duration::seconds(COOKIE_TTL_SECS))
        .build();
    let jar = SignedCookieJar::new(key.clone()).add(cookie);
    // A same-site refresh, not a redirect: Strict cookies are withheld for
    // the rest of a navigation that a cross-site page started.
    (
        jar,
        page(
            StatusCode::OK,
            "<!doctype html><meta http-equiv=\"refresh\" content=\"0;url=/\">\
             <title>Opening app</title><a href=\"/\">Open app</a>",
        ),
    )
        .into_response()
}

fn hop_by_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP.contains(&name.as_str())
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

/// The request's cookies minus Saturn's capability, which the app never sees.
fn app_cookies(headers: &HeaderMap) -> Option<HeaderValue> {
    let kept: Vec<&str> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .filter(|pair| pair.split('=').next().map(str::trim) != Some(COOKIE))
        .collect();
    (!kept.is_empty())
        .then(|| HeaderValue::from_str(&kept.join("; ")).ok())
        .flatten()
}

async fn proxy(target: &super::Target, mut req: Request) -> Option<Response> {
    let upgrade = is_upgrade(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    let (parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_string();
    let mut builder = axum::http::Request::builder()
        .method(parts.method)
        .uri(path);
    let named = connection_named(&parts.headers);
    for (name, value) in &parts.headers {
        if hop_by_hop(name)
            || name == header::COOKIE
            || name.as_str().starts_with("x-saturn-")
            || named.iter().any(|named| named == name.as_str())
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    if let Some(cookies) = app_cookies(&parts.headers) {
        builder = builder.header(header::COOKIE, cookies);
    }
    if upgrade {
        builder = builder
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, parts.headers.get(header::UPGRADE)?);
    }
    let request = builder
        .body(Body::new(http_body_util::Limited::new(
            body,
            MAX_REQUEST_BODY,
        )))
        .ok()?;
    let stream = target.connect().await.ok()?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .ok()?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    let mut upstream =
        match tokio::time::timeout(Duration::from_secs(30), sender.send_request(request)).await {
            Ok(Ok(response)) => response,
            _ => return None,
        };
    let switching = upstream.status() == StatusCode::SWITCHING_PROTOCOLS;
    if switching {
        let client_upgrade = client_upgrade?;
        let server_upgrade = hyper::upgrade::on(&mut upstream);
        tokio::spawn(async move {
            if let (Ok(client), Ok(server)) = tokio::join!(client_upgrade, server_upgrade) {
                let _ = tokio::io::copy_bidirectional(
                    &mut TokioIo::new(client),
                    &mut TokioIo::new(server),
                )
                .await;
            }
        });
    }
    let (parts, incoming) = upstream.into_parts();
    let mut response = Response::new(Body::new(incoming));
    *response.status_mut() = parts.status;
    let named = connection_named(&parts.headers);
    for (name, value) in &parts.headers {
        let upgrade_header = name == header::CONNECTION || name == header::UPGRADE;
        if (hop_by_hop(name) && !(switching && upgrade_header))
            || named.iter().any(|named| named == name.as_str())
            || !app_header(name, value)
        {
            continue;
        }
        response.headers_mut().append(name, value.clone());
    }
    Some(response)
}

/// Extra hop-by-hop names an upstream lists in `Connection`, lowercased.
fn connection_named(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !matches!(token.as_str(), "" | "upgrade" | "close" | "keep-alive"))
        .collect()
}

/// Drops app headers that could weaken the origin policy or reach Saturn.
fn app_header(name: &HeaderName, value: &HeaderValue) -> bool {
    if name.as_str().starts_with("content-security-policy") {
        return false;
    }
    if name == header::SET_COOKIE {
        let Ok(value) = value.to_str() else {
            return false;
        };
        let mut attributes = value.split(';');
        let cookie_name = attributes.next().and_then(|pair| pair.split('=').next());
        return cookie_name.map(str::trim) != Some(COOKIE)
            && !attributes
                .any(|attribute| attribute.trim().to_ascii_lowercase().starts_with("domain"));
    }
    true
}

fn secure_response(headers: &mut HeaderMap, id: &str, port: Option<u16>) {
    let policy = content_security_policy(id, port);
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, policy.as_str()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_str(value).expect("static header"));
    }
}

#[cfg(test)]
#[path = "origin_tests.rs"]
mod tests;
