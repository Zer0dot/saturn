use super::{ApiError, AppState};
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
#[cfg(not(feature = "hosted"))]
const CANVAS_COOKIE: &str = "saturn_canvas_operator";

#[derive(Deserialize)]
struct ExchangeRequest {
    token: String,
}

#[derive(Deserialize, Serialize)]
struct Capability {
    origin: String,
    expires: i64,
    token_hash: String,
    // Legacy launcher cookies are valid only on the unprefixed Default API.
    #[serde(default)]
    path_prefix: String,
}

#[cfg(not(feature = "hosted"))]
#[derive(Deserialize, Serialize)]
struct CanvasGrant {
    authority: Capability,
    canvas_id: String,
    user_id: String,
}

pub fn routes(_state: &AppState) -> Router<AppState> {
    let routes = Router::new().route("/operator/session", post(exchange));
    #[cfg(not(feature = "hosted"))]
    let routes = if (_state.config.selfhost.managed_vm || _state.config.selfhost.native)
        && _state.config.paths.canvas_id == crate::db::DEFAULT_CANVAS_ID
        && _state.config.api.path_prefix.is_empty()
    {
        routes.merge(
            Router::new()
                .route("/operator/canvas-session", post(canvas_session))
                .route_layer(axum::middleware::from_fn_with_state(
                    _state.clone(),
                    super::auth::require_auth,
                )),
        )
    } else {
        routes
    };
    routes
}

fn fingerprint(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// The configured operator token; shorter than 32 bytes authorizes nothing.
fn operator_token(config: &crate::config::Config) -> Option<&str> {
    config
        .selfhost
        .operator_token
        .as_deref()
        .filter(|t| t.len() >= 32)
}

fn authority_required() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "human_authority_required",
        "Open Saturn from the trusted launcher to authorize this browser",
    )
}

fn foreign_origin() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "management_origin_required",
        "Management requests must come from the Saturn browser origin",
    )
}

pub(super) fn forbidden() -> Response {
    authority_required().into_response()
}

pub(super) fn origin_rejected() -> Response {
    foreign_origin().into_response()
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
    is_loopback_http(&local).then_some(local)
}

fn is_loopback_http(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(address)) => address == std::net::Ipv4Addr::LOCALHOST,
            Some(url::Host::Ipv6(address)) => address == std::net::Ipv6Addr::LOCALHOST,
            _ => false,
        }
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

pub(super) fn same_origin(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    callback: bool,
) -> bool {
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
) -> Result<(SignedCookieJar, StatusCode), ApiError> {
    if !same_origin(&state, &headers, &Method::POST, false) {
        return Err(foreign_origin());
    }
    let expected = operator_token(&state.config).ok_or_else(authority_required)?;
    if !bool::from(body.token.as_bytes().ct_eq(expected.as_bytes())) {
        return Err(authority_required());
    }
    let origin = request_origin(&state, &headers).ok_or_else(foreign_origin)?;
    let now = chrono::Utc::now().timestamp();
    let capability = Capability {
        origin,
        expires: now + MAX_AGE,
        token_hash: fingerprint(expected),
        path_prefix: state.config.api.path_prefix.clone(),
    };
    let cookie = authority_cookie(
        COOKIE_NAME,
        &capability,
        state.config.api.api_base(),
        MAX_AGE,
        capability.origin.starts_with("https://"),
    );
    Ok((jar.add(cookie), StatusCode::NO_CONTENT))
}

fn authority_cookie(
    name: &'static str,
    value: &impl Serialize,
    path: String,
    max_age: i64,
    secure: bool,
) -> Cookie<'static> {
    Cookie::build((
        name,
        serde_json::to_string(value).expect("serializable authority"),
    ))
    .http_only(true)
    .secure(secure)
    .same_site(SameSite::Lax)
    .path(path)
    .max_age(cookie::time::Duration::seconds(max_age))
    .build()
}

fn valid_authority(state: &AppState, headers: &HeaderMap, capability: &Capability) -> bool {
    let Some(token) = operator_token(&state.config) else {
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

fn launcher_authority(state: &AppState, headers: &HeaderMap) -> Option<Capability> {
    let jar = SignedCookieJar::from_headers(headers, state.session_key.clone());
    let capability: Capability = serde_json::from_str(jar.get(COOKIE_NAME)?.value()).ok()?;
    (capability.path_prefix == state.config.api.path_prefix
        && valid_authority(state, headers, &capability))
    .then_some(capability)
}

/// Default has no canvas owner. A configured hosted tenant requires its owner
/// over verified edge transit; otherwise only an explicit launcher grant
/// authorizes renaming. A delegated child or Tailnet grant is not enough.
pub(super) fn can_rename_default(state: &AppState, headers: &HeaderMap, _user_id: &str) -> bool {
    #[cfg(feature = "hosted")]
    if state.config.tenant.owner.is_some() || state.config.tenant.edge_proof.is_some() {
        return state.config.tenant.owner.as_deref() == Some(_user_id)
            && trusted_edge(state, headers);
    }
    launcher_authority(state, headers).is_some()
}

#[cfg(not(feature = "hosted"))]
#[derive(Deserialize)]
struct CanvasSessionRequest {
    canvas_id: String,
    #[serde(default)]
    invite: Option<String>,
}

/// Unlike the legacy MemberGate, a delegated grant requires a present registry
/// row as well as explicit membership, even on the invite-accept route.
#[cfg(not(feature = "hosted"))]
async fn registered_member(
    pool: &crate::db::SqlitePool,
    canvas_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM us.canvases c JOIN us.canvas_members m \
         ON m.canvas_id = c.id WHERE c.id = ? AND m.user_id = ?)",
    )
    .bind(canvas_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
}

#[cfg(not(feature = "hosted"))]
async fn canvas_session(
    State(state): State<AppState>,
    super::auth::CurrentUser(user): super::auth::CurrentUser,
    jar: SignedCookieJar,
    headers: HeaderMap,
    Json(body): Json<CanvasSessionRequest>,
) -> Result<Response, ApiError> {
    use crate::db;

    if !same_origin(&state, &headers, &Method::POST, false) {
        return Err(foreign_origin());
    }
    let Some(mut authority) = launcher_authority(&state, &headers)
        .filter(|authority| is_loopback_http(&authority.origin))
    else {
        return Err(authority_required());
    };
    let canvas = body.canvas_id;
    let unknown = || ApiError::not_found("unknown_canvas", "unknown canvas");
    if canvas == db::DEFAULT_CANVAS_ID
        || !(1..=64).contains(&canvas.len())
        || !canvas
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(unknown());
    }
    if !db::user_store::is_attached(&state.pool).await? {
        return Err(authority_required());
    }
    if !db::canvas_registered(&state.pool, &canvas).await? {
        return Err(unknown());
    }
    if let Some(invite) = body.invite {
        let invalid = || ApiError::not_found("invalid_invite", "this invite is not valid");
        if invite.is_empty() || invite.len() > 1024 {
            return Err(invalid());
        }
        // The transaction checks the target and inviter, spends the invite
        // once, and inserts only the normal `member` role.
        if !db::accept_canvas_invite(&state.pool, &canvas, &invite, &user.id).await? {
            return Err(invalid());
        }
    }
    if !registered_member(&state.pool, &canvas, &user.id).await? {
        return Ok(super::auth::not_canvas_member());
    }
    let max_age = authority.expires - chrono::Utc::now().timestamp();
    if max_age <= 0 {
        return Err(authority_required());
    }
    authority.path_prefix = format!("/c/{canvas}");
    let cookie = authority_cookie(
        CANVAS_COOKIE,
        &CanvasGrant {
            canvas_id: canvas.clone(),
            user_id: user.id,
            authority,
        },
        format!("/c/{canvas}/api/v1"),
        max_age,
        false,
    );
    Ok((jar.add(cookie), StatusCode::NO_CONTENT).into_response())
}

#[cfg(not(feature = "hosted"))]
async fn check_canvas_grant(
    state: &AppState,
    headers: &HeaderMap,
    user: Option<&crate::db::User>,
) -> Result<bool, sqlx::Error> {
    let canvas = &state.config.paths.canvas_id;
    if !(state.config.selfhost.managed_vm || state.config.selfhost.native)
        || canvas == crate::db::DEFAULT_CANVAS_ID
        || state.config.api.path_prefix != format!("/c/{canvas}")
    {
        return Ok(false);
    }
    let Some(user) = user else {
        return Ok(false);
    };
    let jar = SignedCookieJar::from_headers(headers, state.session_key.clone());
    let Some(grant) = jar
        .get(CANVAS_COOKIE)
        .and_then(|cookie| serde_json::from_str::<CanvasGrant>(cookie.value()).ok())
    else {
        return Ok(false);
    };
    if grant.canvas_id != *canvas
        || grant.user_id != user.id
        || grant.authority.path_prefix != state.config.api.path_prefix
        || !is_loopback_http(&grant.authority.origin)
        || !valid_authority(state, headers, &grant.authority)
    {
        return Ok(false);
    }
    registered_member(&state.pool, canvas, &user.id).await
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
        let Some(token) = operator_token(&state.config) else {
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
    if has_callback_authority(&state, req.headers()) {
        return next.run(req).await;
    }
    #[cfg(not(feature = "hosted"))]
    match check_canvas_grant(&state, req.headers(), req.extensions().get()).await {
        Ok(true) => return next.run(req).await,
        Ok(false) => {}
        Err(error) => return ApiError::from(error).into_response(),
    }
    forbidden()
}

pub(super) fn local_launcher_expiry(state: &AppState, headers: &HeaderMap) -> Option<i64> {
    let capability = launcher_authority(state, headers)?;
    is_loopback_http(&capability.origin).then_some(capability.expires)
}

pub(super) fn has_callback_authority(state: &AppState, headers: &HeaderMap) -> bool {
    launcher_authority(state, headers).is_some()
        || trusted_edge(state, headers)
        || trusted_tailnet_ingress(state, headers)
}

pub async fn require_callback_authority(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !same_origin(&state, req.headers(), req.method(), true) {
        return origin_rejected();
    }
    if !has_callback_authority(&state, req.headers()) {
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
    fn operator_token_shorter_than_32_bytes_authorizes_nothing() {
        for (token, usable) in [
            (None, false),
            (Some("a".repeat(31)), false),
            (Some("a".repeat(32)), true),
        ] {
            let mut config = crate::config::Config::default();
            config.selfhost.operator_token = token.clone();
            assert_eq!(operator_token(&config).is_some(), usable, "{token:?}");
        }
    }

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
