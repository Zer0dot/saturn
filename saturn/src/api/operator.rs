use super::{error_response, AppState};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const COOKIE_NAME: &str = "saturn_operator";
// Caddy overwrites this from server policy, NEVER from client forwarding
// headers. It is metadata only after configured edge transit is verified.
const EXTERNAL_PROTO_HEADER: &str = "x-saturn-external-proto";
const MAX_AGE: i64 = 30 * 24 * 60 * 60;

#[derive(Deserialize)]
struct ExchangeRequest {
    token: String,
}

#[derive(Deserialize, Serialize)]
struct Capability {
    origin: String,
    expires: i64,
    token_hash: String,
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/operator/session", post(exchange))
}

fn fingerprint(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn forbidden() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        "human_authority_required",
        "Open Saturn from the trusted launcher to authorize this browser",
    )
}

fn origin_rejected() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        "management_origin_required",
        "Management requests must come from the Saturn browser origin",
    )
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    Some(value)
}

fn canonical_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    if let url::Host::Domain(domain) = url.host()? {
        if domain.is_empty()
            || !domain
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        {
            return None;
        }
    }
    let origin = url.origin().ascii_serialization();
    (raw == origin).then_some(origin)
}

/// Normalize trusted configuration only. Preserve the public URL forms already
/// accepted by ApiConfig::webhook_base while rejecting URL-parser path/control
/// coercions. Request Origin and Host remain subject to canonical_origin.
fn configured_origin(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim().trim_end_matches('/');
    let (_, authority) = trimmed.split_once("://")?;
    if authority.contains('/') || authority.contains('\\') {
        return None;
    }
    let url = url::Url::parse(trimmed).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    canonical_origin(&url.origin().ascii_serialization())
}

pub(super) fn request_origin(state: &AppState, headers: &HeaderMap) -> Option<String> {
    if let Some(external) = state.config.api.external_base_url.as_deref() {
        return configured_request_origin(headers, external);
    }
    request_origin_from_headers(headers, trusted_edge(state, headers))
}

/// A configured public URL is server policy, not proxy metadata. Its exact
/// canonical authority must match Host. The launcher independently exposes
/// canonical loopback HTTP origins on a user-selected port; preserve those
/// local origins without letting a forwarded header select either branch.
fn configured_request_origin(headers: &HeaderMap, external: &str) -> Option<String> {
    let external = configured_origin(external)?;
    let host = single_header(headers, "host")?;
    let (_, authority) = external.split_once("://")?;
    if host == authority {
        return Some(external);
    }
    let local = canonical_origin(&format!("http://{host}"))?;
    let url = url::Url::parse(&local).ok()?;
    let loopback = match url.host()? {
        url::Host::Domain(domain) => domain == "localhost",
        url::Host::Ipv4(address) => address == std::net::Ipv4Addr::LOCALHOST,
        url::Host::Ipv6(address) => address == std::net::Ipv6Addr::LOCALHOST,
    };
    loopback.then_some(local)
}

pub(super) fn request_origin_from_headers(
    headers: &HeaderMap,
    edge_verified: bool,
) -> Option<String> {
    let host = single_header(headers, "host")?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    let scheme = if edge_verified && headers.contains_key(EXTERNAL_PROTO_HEADER) {
        match single_header(headers, EXTERNAL_PROTO_HEADER)? {
            "http" => "http",
            "https" => "https",
            _ => return None,
        }
    } else {
        "http"
    };
    // Without genuine configured edge proof, client XFP and copied internal
    // metadata cannot change the plain-HTTP local management origin.
    canonical_origin(&format!("{scheme}://{host}"))
}

fn same_origin(state: &AppState, headers: &HeaderMap, method: &Method, callback: bool) -> bool {
    let Some(expected) = request_origin(state, headers) else {
        return false;
    };
    if let Some(site) = single_header(headers, "sec-fetch-site") {
        let trusted_navigation = callback
            && site == "cross-site"
            && single_header(headers, "sec-fetch-mode") == Some("navigate")
            && single_header(headers, "sec-fetch-dest") == Some("document");
        if !(matches!(site, "same-origin" | "none") || trusted_navigation) {
            return false;
        }
    } else if headers.contains_key("sec-fetch-site") {
        return false;
    }
    if headers.contains_key(header::ORIGIN) {
        return single_header(headers, "origin")
            .and_then(canonical_origin)
            .is_some_and(|origin| origin == expected);
    }
    matches!(*method, Method::GET | Method::HEAD)
}

async fn exchange(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Json(body): Json<ExchangeRequest>,
) -> Response {
    if !same_origin(&state, &headers, &Method::POST, false) {
        return origin_rejected();
    }
    let Some(expected) = state.config.selfhost.operator_token.as_deref() else {
        return forbidden();
    };
    if expected.len() < 32 || !bool::from(body.token.as_bytes().ct_eq(expected.as_bytes())) {
        return forbidden();
    }
    let Some(origin) = request_origin(&state, &headers) else {
        return origin_rejected();
    };
    let secure = origin.starts_with("https://");
    let capability = Capability {
        origin,
        expires: chrono::Utc::now().timestamp() + MAX_AGE,
        token_hash: fingerprint(expected),
    };
    let cookie = Cookie::build((COOKIE_NAME, serde_json::to_string(&capability).unwrap()))
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Lax)
        .path(state.config.api.api_base())
        .max_age(cookie::time::Duration::seconds(MAX_AGE))
        .build();
    (jar.add(cookie), StatusCode::NO_CONTENT).into_response()
}

fn has_capability(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = state
        .config
        .selfhost
        .operator_token
        .as_deref()
        .filter(|t| t.len() >= 32)
    else {
        return false;
    };
    let jar = SignedCookieJar::from_headers(headers, state.session_key.clone());
    let Some(cookie) = jar.get(COOKIE_NAME) else {
        return false;
    };
    let Ok(capability) = serde_json::from_str::<Capability>(cookie.value()) else {
        return false;
    };
    capability.expires > chrono::Utc::now().timestamp()
        && request_origin(state, headers).is_some_and(|origin| capability.origin == origin)
        && bool::from(
            capability
                .token_hash
                .as_bytes()
                .ct_eq(fingerprint(token).as_bytes()),
        )
}

fn trusted_edge(state: &AppState, headers: &HeaderMap) -> bool {
    #[cfg(feature = "hosted")]
    {
        state
            .config
            .tenant
            .edge_proof
            .as_deref()
            .filter(|proof| !proof.is_empty())
            .is_some_and(|proof| super::auth::has_edge_proof(headers, proof))
    }
    #[cfg(not(feature = "hosted"))]
    {
        let _ = (state, headers);
        false
    }
}

// Only the protected host Serve backend may inject this server proof.
fn trusted_tailnet_ingress(state: &AppState, headers: &HeaderMap) -> bool {
    #[cfg(not(feature = "hosted"))]
    {
        if !state.config.selfhost.managed_vm || state.config.api.external_base_url.is_none() {
            return false;
        }
        let Some(token) = state
            .config
            .selfhost
            .operator_token
            .as_deref()
            .filter(|t| t.len() >= 32)
        else {
            return false;
        };
        let expected = hex::encode(Sha256::digest(format!("saturn-tailnet-ingress\0{token}")));
        single_header(headers, "x-saturn-tailnet-proof")
            .is_some_and(|proof| bool::from(proof.as_bytes().ct_eq(expected.as_bytes())))
    }
    #[cfg(feature = "hosted")]
    {
        let _ = (state, headers);
        false
    }
}

pub async fn require_authority(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !same_origin(&state, req.headers(), req.method(), false) {
        return origin_rejected();
    }
    // Existing identity middleware must validate the human session first.
    if !has_capability(&state, req.headers())
        && !trusted_edge(&state, req.headers())
        && !trusted_tailnet_ingress(&state, req.headers())
    {
        return forbidden();
    }
    next.run(req).await
}

pub async fn require_callback_authority(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !same_origin(&state, req.headers(), req.method(), true) {
        return origin_rejected();
    }
    if !has_capability(&state, req.headers())
        && !trusted_edge(&state, req.headers())
        && !trusted_tailnet_ingress(&state, req.headers())
    {
        return forbidden();
    }
    next.run(req).await
}

pub async fn reject_foreign_origin(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if (req.headers().contains_key(header::ORIGIN) || req.headers().contains_key("sec-fetch-site"))
        && !same_origin(&state, req.headers(), req.method(), false)
    {
        return origin_rejected();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_parser_rejects_opaque_and_embedded_credentials() {
        for raw in [
            "null",
            "https://a.example/",
            "https://user@a.example",
            "https://a.example/x",
            "https://a.example?x",
        ] {
            assert!(canonical_origin(raw).is_none(), "{raw}");
        }
        assert_eq!(
            canonical_origin("http://192.0.2.1:8080"),
            Some("http://192.0.2.1:8080".into())
        );
    }

    #[test]
    fn configured_origin_pins_exact_authority_and_ignores_proxy_metadata() {
        let mut headers = HeaderMap::new();
        headers.insert("host", "saturn.example:8443".parse().unwrap());
        for (key, value) in [
            ("x-forwarded-proto", "http"),
            ("x-saturn-external-proto", "http"),
            ("x-forwarded-host", "foreign.example"),
        ] {
            headers.insert(key, value.parse().unwrap());
        }
        assert_eq!(
            configured_request_origin(&headers, "https://saturn.example:8443"),
            Some("https://saturn.example:8443".into())
        );
        assert!(configured_request_origin(&headers, "https://saturn.example").is_none());
        headers.append("host", "foreign.example".parse().unwrap());
        assert!(configured_request_origin(&headers, "https://saturn.example:8443").is_none());
    }

    #[test]
    fn configured_remote_origin_preserves_only_canonical_launcher_loopback_http() {
        for host in [
            "localhost:9000",
            "127.0.0.1:9090",
            "[::1]:8080",
            "localhost",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            headers.insert("x-forwarded-proto", "https".parse().unwrap());
            headers.insert("x-saturn-external-proto", "https".parse().unwrap());
            assert_eq!(
                configured_request_origin(&headers, "https://saturn.example"),
                Some(format!("http://{host}")),
                "{host}"
            );
        }
        for host in [
            "foreign.example",
            "other.localhost",
            "LOCALHOST",
            "127.1",
            "127.0.0.2",
            "localhost:80",
            "user@localhost",
            "localhost/foreign",
            "localhost,foreign",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            assert!(
                configured_request_origin(&headers, "https://saturn.example").is_none(),
                "{host}"
            );
        }
    }

    #[test]
    fn configured_public_url_rejects_unsafe_url_components() {
        let mut headers = HeaderMap::new();
        headers.insert("host", "saturn.example".parse().unwrap());
        for external in [
            "",
            "javascript://saturn.example",
            "https://user@saturn.example",
            "https://saturn.example/foreign",
            "https://saturn.example?foreign",
            "https://saturn.example#foreign",
            "https://saturn.example,foreign",
            "https://saturn.example/.",
            "https://saturn.example/foreign/..",
            "https://saturn.example\\foreign",
            "https://saturn_example",
            "https://saturn.example\n",
            "https://saturn.\texample",
            "https://saturn.example\u{7f}",
        ] {
            assert!(
                configured_request_origin(&headers, external).is_none(),
                "{external}"
            );
        }
    }

    #[test]
    fn trusted_configuration_normalizes_existing_valid_public_url_forms_only() {
        for (raw, expected) in [
            ("https://saturn.example/", "https://saturn.example"),
            ("  HTTPS://SATURN.example:443/  ", "https://saturn.example"),
            (" HTTP://Saturn.example:80//// ", "http://saturn.example"),
            (
                " HTTPS://Saturn.example:8443/ ",
                "https://saturn.example:8443",
            ),
        ] {
            assert_eq!(configured_origin(raw).as_deref(), Some(expected), "{raw}");
            // Normalization applies to server configuration, never Origin.
            assert!(
                canonical_origin(raw).is_none(),
                "header must stay strict: {raw}"
            );
            let mut headers = HeaderMap::new();
            let authority = expected.split_once("://").unwrap().1;
            headers.insert("host", authority.parse().unwrap());
            assert_eq!(
                configured_request_origin(&headers, raw).as_deref(),
                Some(expected)
            );
            headers.insert("host", authority.to_ascii_uppercase().parse().unwrap());
            assert!(
                configured_request_origin(&headers, raw).is_none(),
                "Host must stay strict"
            );
        }
    }
}
