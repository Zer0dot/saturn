//! Scenes select a declaration by index. Only the built-in tile provider takes
//! parameters; no sandbox-provided URL, headers or credentials reach the wire.

mod public;

use super::{auth::CurrentUser, db_error, AppState};
use crate::{db, mcp::remote::net};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use std::{collections::VecDeque, sync::LazyLock, time::Duration};
use tokio::{
    sync::{Mutex, Semaphore},
    time::Instant,
};
use url::Url;

const PUBLIC: net::Reach = net::Reach { loopback: false };
const INVALID: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;
const BUSY: StatusCode = StatusCode::TOO_MANY_REQUESTS;
const TEXT: &str = "text/plain; charset=utf-8";
const PNG: &str = "image/png";
const DEADLINE: Duration = Duration::from_secs(12);
const WEEK: Duration = Duration::from_secs(7 * 86400);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    user_id: String,
    revision: i64,
    index: usize,
    z: Option<u32>,
    x: Option<u32>,
    y: Option<u32>,
}

// Publication never performs DNS. Guarded resolution happens at connect time.
pub(crate) fn validate_resources(resources: &[String]) -> Result<(), String> {
    if resources.len() > 12 {
        return Err("Expected at most 12 resources".into());
    }
    if resources
        .iter()
        .all(|r| r == "osm" || public_url(r).is_ok())
    {
        Ok(())
    } else {
        Err("Expected osm or an exact public HTTPS URL (≤2048 bytes, default port, no credentials or fragment)".into())
    }
}

fn public_url(raw: &str) -> Result<Url, StatusCode> {
    if raw.len() > 2048
        || !raw.starts_with("https://")
        || raw.bytes().any(|b| !b.is_ascii_graphic() || b == b'\\')
    {
        return Err(INVALID);
    }
    let url = net::check_url(raw, PUBLIC).map_err(|_| INVALID)?;
    let host = url.host_str().ok_or(INVALID)?;
    if !public::host_allowed(&url)
        || url.port().is_some()
        || url.fragment().is_some()
        || !host.contains('.') && url.domain().is_some()
        || host.ends_with('.')
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with("tile.openstreetmap.org")
        || (url.as_str() != raw && url.as_str().strip_suffix("/") != Some(raw))
    {
        return Err(INVALID);
    }
    Ok(url)
}

impl Read {
    fn target(&self, resource: &str) -> Result<Url, StatusCode> {
        match (resource, self.z, self.x, self.y) {
            ("osm", Some(z), Some(x), Some(y)) if z <= 19 && x < 1 << z && y < 1 << z => {
                Url::parse(&format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png"))
                    .map_err(|_| INVALID)
            }
            ("osm", ..) => Err(INVALID),
            (_, None, None, None) => public_url(resource),
            _ => Err(INVALID),
        }
    }
}

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/agents/{id}/scenes/{scene_id}/resources",
        post(fetch).layer(DefaultBodyLimit::max(2048)),
    )
}

async fn fetch(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Path((agent, id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(read): Json<Read>,
) -> Response {
    if read.user_id != user.id {
        return StatusCode::FORBIDDEN.into_response();
    }
    let scene = match db::scene(&state.pool, &agent, &id).await {
        Ok(Some(s))
            if s.revision == read.revision
                && matches!(s.status.as_str(), "active" | "minimized") =>
        {
            s
        }
        Ok(Some(_)) => return StatusCode::CONFLICT.into_response(),
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return db_error(e),
    };
    let Some(resource) = scene.resources.get(read.index) else {
        return INVALID.into_response();
    };
    let Ok(target) = read.target(resource) else {
        return INVALID.into_response();
    };
    static SLOTS: Semaphore = Semaphore::const_new(6);
    let Ok(_slot) = SLOTS.try_acquire() else {
        return BUSY.into_response();
    };
    tokio::time::timeout(DEADLINE, load(target, resource == "osm", &headers))
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT))
        .into_response()
}

#[derive(Clone)]
struct Asset(&'static str, Bytes);

impl IntoResponse for Asset {
    fn into_response(self) -> Response {
        (
            [
                (header::CONTENT_TYPE, self.0),
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; sandbox",
                ),
            ],
            self.1,
        )
            .into_response()
    }
}

#[derive(Default)]
struct Budget(VecDeque<Instant>);
impl Budget {
    fn spend(&mut self, now: Instant, limit: usize) -> Result<(), StatusCode> {
        while self
            .0
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            self.0.pop_front();
        }
        if self.0.len() >= limit {
            return Err(BUSY);
        }
        self.0.push_back(now);
        Ok(())
    }
}

struct Tile {
    url: Url,
    asset: Asset,
    expires: Instant,
    etag: Option<HeaderValue>,
    modified: Option<HeaderValue>,
}

fn web_origin(headers: &HeaderMap) -> Option<String> {
    let url = Url::parse(headers.get(header::REFERER)?.to_str().ok()?).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| format!("{}/", url.origin().ascii_serialization()))
}

async fn load(url: Url, tile: bool, headers: &HeaderMap) -> Result<Asset, StatusCode> {
    static CLIENT: LazyLock<reqwest013::Result<reqwest013::Client>> = LazyLock::new(public::client);
    get(CLIENT.as_ref().map_err(|_| UPSTREAM)?, url, tile, headers).await
}

async fn get(
    client: &reqwest013::Client,
    url: Url,
    tile: bool,
    headers: &HeaderMap,
) -> Result<Asset, StatusCode> {
    static READS: LazyLock<Mutex<Budget>> = LazyLock::new(Default::default);
    static TILES: LazyLock<Mutex<Budget>> = LazyLock::new(Default::default);
    // Shard by tile to coalesce simultaneous views. 16 × 32 × 256 KiB max.
    static CACHE: LazyLock<[Mutex<VecDeque<Tile>>; 16]> = LazyLock::new(Default::default);
    let mut request = client
        .get(url.clone())
        .header(
            header::USER_AGENT,
            "SaturnScenes/1.0 (+https://github.com/Zer0dot/saturn)",
        )
        .header(header::ACCEPT_ENCODING, "identity");
    if !tile {
        READS.lock().await.spend(Instant::now(), 40)?;
        return decode(request.send().await.map_err(|_| UPSTREAM)?, false).await;
    }
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    url.hash(&mut hash);
    let mut cache = CACHE[hash.finish() as usize % CACHE.len()].lock().await;
    let index = cache.iter().position(|item| item.url == url);
    if let Some(i) = index {
        let hit = &cache[i];
        if Instant::now() < hit.expires {
            return Ok(hit.asset.clone());
        }
        if let Some(tag) = &hit.etag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        if let Some(date) = &hit.modified {
            request = request.header(header::IF_MODIFIED_SINCE, date);
        }
    }
    if let Some(origin) = web_origin(headers) {
        request = request.header(header::REFERER, origin);
    }
    TILES.lock().await.spend(Instant::now(), 120)?;
    let response = request.send().await.map_err(|_| UPSTREAM)?;
    if response.status() == StatusCode::NOT_MODIFIED {
        let hit = &mut cache[index.ok_or(UPSTREAM)?];
        hit.expires = Instant::now() + WEEK;
        return Ok(hit.asset.clone());
    }
    let validator = |name| {
        response
            .headers()
            .get(name)
            .filter(|v| v.len() <= 512)
            .cloned()
    };
    let etag = validator(header::ETAG);
    let modified = validator(header::LAST_MODIFIED);
    let asset = decode(response, true).await?;
    if let Some(i) = index {
        cache.remove(i);
    }
    if cache.len() >= 32 {
        cache.pop_front();
    }
    cache.push_back(Tile {
        url,
        asset: asset.clone(),
        expires: Instant::now() + WEEK,
        etag,
        modified,
    });
    Ok(asset)
}

async fn decode(response: reqwest013::Response, tile: bool) -> Result<Asset, StatusCode> {
    if response.status() != StatusCode::OK {
        return Err(UPSTREAM);
    }
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(UPSTREAM)?
        .split(';')
        .next()
        .ok_or(UPSTREAM)?
        .trim()
        .to_ascii_lowercase();
    let cap = if tile { 256 * 1024 } else { 2 * 1024 * 1024 };
    let bytes = net::capped_bytes(response, cap)
        .await
        .map_err(|_| UPSTREAM)?;
    let kind = match mime.as_str() {
        PNG if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => PNG,
        _ if tile => return Err(UPSTREAM),
        "image/jpeg" if bytes.starts_with(b"\xff\xd8\xff") => "image/jpeg",
        "image/webp" if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
            "image/webp"
        }
        "text/plain" if std::str::from_utf8(&bytes).is_ok() => TEXT,
        m if m == "application/json" || m.starts_with("application/") && m.ends_with("+json") => {
            let json = std::str::from_utf8(&bytes).map_err(|_| UPSTREAM)?;
            serde_json::from_str::<serde::de::IgnoredAny>(json).map_err(|_| UPSTREAM)?;
            TEXT
        }
        _ => return Err(UPSTREAM),
    };
    if kind != TEXT {
        let imagesize::ImageSize { width, height } =
            imagesize::blob_size(&bytes).map_err(|_| UPSTREAM)?;
        let max_side = if tile { 256 } else { 4096 };
        if width.min(height) == 0
            || width.max(height) > max_side
            || width * height > 8 * 1024 * 1024
        {
            return Err(UPSTREAM);
        }
    }
    Ok(Asset(kind, bytes.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x01\0\0\0\x01\0";

    fn read() -> Read {
        serde_json::from_value(json!({"user_id":"u","revision":1,"index":0})).unwrap()
    }

    #[test]
    fn declarations_reject_private_ambiguous_and_dynamic_targets() {
        let public = "https://example.org/data?date=1";
        assert_eq!(read().target(public).unwrap().as_str(), public);
        assert!(validate_resources(&[public.into(), "osm".into()]).is_ok());
        assert!(validate_resources(&vec!["osm".into(); 13]).is_err());
        assert!(read().target("osm").is_err());
        for raw in [
            "http://example.org",
            "https://localhost/",
            "https://a.localhost/",
            "https://127.1",
            "https://2130706433/",
            "https://0xa000001",
            "https://169.254.169.254/",
            "https://168.63.129.16/",
            "https://[fd00::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://user:pass@example.org/",
            "https://@example.org/",
            "https://example.org:8443/",
            "https://example.org/#x",
            "https://example.org\n/",
            "https://example.org/../a",
            "https://a.tile.openstreetmap.org/0/0/0.png",
            "https://tile.openstreetmap.org/0/0/0.png",
        ] {
            assert!(validate_resources(&[raw.to_string()]).is_err(), "{raw}");
            assert!(read().target(raw).is_err(), "{raw}");
        }
    }

    proptest! {
        #[test]
        fn tile_coordinates_are_bounded_by_zoom(z in 0u32..40, x in 0u32..524289, y in 0u32..524289) {
            let request = Read {z: Some(z), x: Some(x), y: Some(y), ..read()};
            prop_assert!(request.target("https://example.org/").is_err());
            let result = request.target("osm");
            if z <= 19 && x.max(y) < 2u32.pow(z) {
                prop_assert_eq!(result.unwrap().to_string(),format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png"));
            } else {
                prop_assert_eq!(result.err(),Some(INVALID));
            }
        }
    }

    #[tokio::test]
    async fn only_tile_requests_carry_the_web_origin_and_repeat_views_share_one_get() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(PNG_HEADER.to_vec(), PNG))
            .expect(2)
            .mount(&server)
            .await;
        let url = Url::parse(&server.uri()).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://app.example/secret?x=1"),
        );
        headers.insert(header::COOKIE, HeaderValue::from_static("session=private"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer private"),
        );
        let client = net::client(net::Reach { loopback: true }).unwrap();
        let request = || get(&client, url.clone(), true, &headers);
        let (a, b) = tokio::join!(request(), request());
        assert_eq!(a.unwrap().1, b.unwrap().1);
        get(&client, url, false, &headers).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].headers[header::REFERER], "https://app.example/");
        assert!(!requests[1].headers.contains_key(header::REFERER));
        for req in requests {
            assert!(req.headers[header::USER_AGENT]
                .to_str()
                .unwrap()
                .starts_with("SaturnScenes/"));
            assert!(!req.headers.contains_key(header::COOKIE));
            assert!(!req.headers.contains_key(header::AUTHORIZATION));
        }
    }

    fn upstream(status: u16, mime: &str, bytes: Vec<u8>) -> reqwest013::Response {
        axum::http::Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, mime)
            .header(header::SET_COOKIE, "a=b")
            .header(header::LOCATION, "https://example.org/")
            .body(bytes)
            .unwrap()
            .into()
    }

    #[tokio::test]
    async fn only_bounded_inert_data_reaches_the_browser() {
        for (mime, body, expected) in [
            ("application/geo+json", b"{}".as_slice(), TEXT),
            ("text/plain; charset=utf-8", b"plain", TEXT),
            (PNG, PNG_HEADER, PNG),
            (
                "image/jpeg",
                b"\xff\xd8\xff\xc0\0\x11\x08\0\x10\0\x10\x03",
                "image/jpeg",
            ),
            (
                "image/webp",
                b"RIFF1234WEBPVP8L\0\0\0\0\x2f\0\0\0\0",
                "image/webp",
            ),
        ] {
            let response = decode(upstream(200, mime, body.to_vec()), false)
                .await
                .unwrap()
                .into_response();
            let headers = response.headers();
            assert_eq!(headers[header::CONTENT_TYPE], expected);
            assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert!(!headers.contains_key(header::SET_COOKIE));
            assert!(!headers.contains_key(header::LOCATION));
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 32)
                    .await
                    .unwrap(),
                body
            );
        }
        for (code, mime, body) in [
            (302, "text/plain", vec![]),
            (200, "text/html", vec![]),
            (200, "image/svg+xml", vec![]),
            (200, "application/javascript", vec![]),
            (200, PNG, b"<html>".to_vec()),
            (200, "application/json", b"not json".to_vec()),
            (200, "application/json", vec![34, 255, 34]),
            (200, "text/plain", vec![255]),
            (200, "text/plain", vec![0; 2 * 1024 * 1024 + 1]),
        ] {
            assert_eq!(
                decode(upstream(code, mime, body), false).await.err(),
                Some(UPSTREAM)
            );
        }
        assert!(decode(upstream(200, "text/plain", b"text".to_vec()), true)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn compact_image_headers_cannot_request_unbounded_decodes() {
        for (width, height, tile) in [
            (0u32, 1u32, false),
            (4097, 1, false),
            (4096, 2049, false),
            (257, 256, true),
        ] {
            let mut body = PNG_HEADER.to_vec();
            body[16..20].copy_from_slice(&width.to_be_bytes());
            body[20..24].copy_from_slice(&height.to_be_bytes());
            assert_eq!(
                decode(upstream(200, PNG, body), tile).await.err(),
                Some(UPSTREAM)
            );
        }
    }

    #[test]
    fn rate_limit_replenishes_only_after_the_rolling_window() {
        let now = Instant::now();
        let mut budget = Budget::default();
        budget.spend(now, 1).unwrap();
        assert_eq!(budget.spend(now + Duration::from_secs(59), 1), Err(BUSY));
        budget.spend(now + Duration::from_secs(60), 1).unwrap();
    }
}
