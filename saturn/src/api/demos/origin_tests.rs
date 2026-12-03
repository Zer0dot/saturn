use super::*;
use crate::api::demos::{routes, DemoState, Endpoint, Target};
use axum::extract::ws::{Message as WsMessage, WebSocketUpgrade};
use axum::response::sse::{Event, Sse};
use axum::routing::get;
use axum::Router;
use futures::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn headers(host: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, host.parse().unwrap());
    headers
}

fn target(registry: &DemoRegistry, port: u16) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    registry.0.lock().unwrap().targets.insert(
        id.clone(),
        Arc::new(Target {
            agent_id: "fixture-agent".into(),
            port,
            endpoint: Endpoint::Native,
            stop: watch::channel(false).0,
        }),
    );
    id
}

#[test]
fn only_canonical_app_hosts_reach_the_proxy_and_other_localhost_names_are_refused() {
    let id = "0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a";
    assert_eq!(
        classify(&headers(&format!("app-{id}.localhost:8080"))),
        AppHost::App {
            id: id.into(),
            port: Some(8080)
        }
    );
    assert_eq!(
        classify(&headers(&format!("app-{id}.localhost"))),
        AppHost::App {
            id: id.into(),
            port: None
        }
    );
    for host in [
        format!("APP-{id}.localhost:8080"),
        format!("app-{}.localhost", id.to_uppercase()),
        format!("app-{id}.localhost.:8080"),
        format!("app-{id}.localhost:"),
        format!("app-{id}.localhost:x"),
        format!("app-{id}.localhost:99999"),
        format!("x.app-{id}.localhost"),
        format!("{id}.localhost"),
        "app-not-a-uuid.localhost".into(),
        "foo.localhost:8080".into(),
        ".localhost".into(),
    ] {
        assert_eq!(classify(&headers(&host)), AppHost::Invalid, "{host}");
    }
    for host in [
        "localhost:8080",
        "127.0.0.1:8080",
        "[::1]:8080",
        "tenant.test",
    ] {
        assert_eq!(classify(&headers(host)), AppHost::Saturn, "{host}");
    }
}

#[test]
fn app_origin_is_derived_only_from_loopback_saturn_hosts() {
    let id = "0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a";
    for (host, origin) in [
        ("localhost:8080", "http://app-ID.localhost:8080"),
        ("127.0.0.1:9123", "http://app-ID.localhost:9123"),
        ("[::1]:8080", "http://app-ID.localhost:8080"),
        ("localhost", "http://app-ID.localhost"),
    ] {
        assert_eq!(
            app_origin_for(&headers(host), id).as_deref(),
            Some(origin.replace("ID", id).as_str()),
            "{host}"
        );
    }
    for host in [
        "saturn.tailnet.ts.net",
        "192.168.1.5:8080",
        "localhost.evil:8080",
        "127.0.0.2:8080",
    ] {
        assert!(app_origin_for(&headers(host), id).is_none(), "{host}");
    }
}

#[test]
fn tickets_are_single_use_bound_to_one_running_app_and_expire() {
    let registry = DemoRegistry::default();
    let app = target(&registry, 1);
    let other = target(&registry, 2);
    assert!(registry.mint_ticket("not-running").is_none());

    let ticket = registry.mint_ticket(&app).unwrap();
    assert_eq!(ticket.len(), 64);
    assert!(!registry.redeem_ticket(&app, "forged"));
    assert!(registry.redeem_ticket(&app, &ticket));
    assert!(!registry.redeem_ticket(&app, &ticket), "replayed");

    let ticket = registry.mint_ticket(&app).unwrap();
    assert!(!registry.redeem_ticket(&other, &ticket), "other app");
    assert!(!registry.redeem_ticket(&app, &ticket), "spent on mismatch");

    let ticket = registry.mint_ticket(&app).unwrap();
    registry.expire_tickets();
    assert!(!registry.redeem_ticket(&app, &ticket), "expired");

    let ticket = registry.mint_ticket(&app).unwrap();
    registry.stop(&app);
    assert!(!registry.redeem_ticket(&app, &ticket), "stopped app");
}

#[test]
fn pending_tickets_are_bounded() {
    let registry = DemoRegistry::default();
    let app = target(&registry, 1);
    for _ in 0..MAX_TICKETS * 2 {
        assert!(registry.mint_ticket(&app).is_some());
    }
    assert_eq!(registry.0.lock().unwrap().tickets.len(), MAX_TICKETS);
    let newest = registry.mint_ticket(&app).unwrap();
    assert!(
        registry.redeem_ticket(&app, &newest),
        "flooding never blocks"
    );
}

#[test]
fn ambiguous_or_undecodable_localhost_hosts_fail_closed() {
    let app = "app-0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a.localhost";
    let mut two = headers("localhost:8080");
    two.append(header::HOST, app.parse().unwrap());
    assert_eq!(classify(&two), AppHost::Invalid);
    let mut raw = HeaderMap::new();
    raw.insert(
        header::HOST,
        HeaderValue::from_bytes(b"\xffx.LOCALHOST:8080").unwrap(),
    );
    assert_eq!(classify(&raw), AppHost::Invalid);
    let mut saturn = headers("localhost:8080");
    saturn.append(header::HOST, "tenant.test".parse().unwrap());
    assert_eq!(classify(&saturn), AppHost::Saturn);
}

#[test]
fn connection_listed_headers_are_treated_as_hop_by_hop() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONNECTION,
        "X-Secret, close, Upgrade".parse().unwrap(),
    );
    assert_eq!(connection_named(&headers), ["x-secret"]);
}

#[test]
fn grant_key_is_distinct_from_the_session_key() {
    let session = Key::generate();
    let derived = grant_key(&session);
    assert_ne!(derived.master(), session.master());
    assert_eq!(derived.master(), grant_key(&session).master());
}

#[test]
fn csp_allows_only_self_and_the_artifact_cdns() {
    let id = "0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a";
    let cdns = "https://cdnjs.cloudflare.com https://cdn.jsdelivr.net/npm/ https://unpkg.com https://cdn.tailwindcss.com https://code.jquery.com";
    assert_eq!(
        content_security_policy(id, Some(8080)),
        format!(
            "default-src 'self'; script-src 'self' 'unsafe-inline' {cdns}; \
             style-src 'self' 'unsafe-inline' {cdns} https://fonts.googleapis.com; \
             font-src 'self' data: https://fonts.gstatic.com {cdns}; \
             img-src 'self' data: blob: https:; media-src 'self' data: blob:; \
             connect-src 'self' ws://app-{id}.localhost:8080; worker-src 'self' blob:; \
             object-src 'none'; base-uri 'self'; form-action 'self'; \
             frame-ancestors http://localhost:8080 http://127.0.0.1:8080 http://[::1]:8080"
        )
    );
}

async fn fixture_app() -> u16 {
    let app = Router::new()
        .route(
            "/",
            get(|| async {
                (
                    [("content-security-policy", "script-src *")],
                    Html("<script type=\"module\" src=\"/x.js\"></script>"),
                )
            }),
        )
        .route(
            "/echo",
            get(|headers: HeaderMap| async move {
                axum::Json(serde_json::json!({
                    "cookie": headers.get("cookie").and_then(|v| v.to_str().ok()),
                    "host": headers.get("host").and_then(|v| v.to_str().ok()),
                    "saturn": headers.get("x-saturn-external-proto").is_some(),
                }))
            }),
        )
        .route(
            "/cookies",
            get(|| async {
                axum::response::AppendHeaders([
                    ("set-cookie", "mine=1; Path=/; HttpOnly"),
                    ("set-cookie", "saturn_user=evil; Domain=localhost; Path=/"),
                    ("set-cookie", "toss=1; path=/; DOMAIN=.localhost"),
                    ("set-cookie", "saturn_app=evil; Path=/"),
                ])
            }),
        )
        .route(
            "/sse",
            get(|| async {
                let first = futures::stream::once(async {
                    Ok::<_, std::convert::Infallible>(Event::default().data("tick"))
                });
                Sse::new(first.chain(futures::stream::pending()))
            }),
        )
        .route(
            "/ws",
            get(|ws: WebSocketUpgrade| async {
                ws.protocols(["vite-hmr"])
                    .on_upgrade(|mut socket| async move {
                        while let Some(Ok(WsMessage::Text(text))) = socket.next().await {
                            let reply = format!("echo:{text}");
                            if socket.send(WsMessage::Text(reply.into())).await.is_err() {
                                break;
                            }
                        }
                    })
            }),
        );
    serve_on_loopback(app).await
}

async fn serve_on_loopback(app: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// Saturn's viewer route behind the same outer gate the production router uses.
async fn saturn(registry: DemoRegistry, key: Key) -> u16 {
    let state = DemoState {
        registry: registry.clone(),
        api_base: "/api/v1".into(),
        app_origin: Some(key.clone()),
    };
    let app = Router::new()
        .nest("/api/v1", routes::<DemoState>())
        .route("/api/v1/secret", get(|| async { "saturn-api" }))
        .with_state(state)
        .layer(axum::middleware::from_fn(
            move |req: Request, next: axum::middleware::Next| {
                let registry = registry.clone();
                let key = key.clone();
                async move { gate(&registry, Some(&key), req, next).await }
            },
        ));
    serve_on_loopback(app).await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

struct Session {
    client: reqwest::Client,
    base: String,
    host: String,
    cookie: String,
}

impl Session {
    fn get(&self, path: &str, cookie: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .header("host", &self.host)
            .header("cookie", cookie)
            .header("x-saturn-external-proto", "https")
    }
}

async fn enter(port: u16, registry: &DemoRegistry, id: &str) -> Session {
    let client = client();
    let base = format!("http://127.0.0.1:{port}");
    let view = client
        .get(format!("{base}/api/v1/demos/{id}/view"))
        .header("host", format!("localhost:{port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(view.status(), StatusCode::SEE_OTHER);
    assert_eq!(view.headers()["referrer-policy"], "no-referrer");
    let location = view.headers()["location"].to_str().unwrap().to_string();
    let host = format!("app-{id}.localhost:{port}");
    let prefix = format!("http://{host}{ENTER_PATH}?ticket=");
    let ticket = location.strip_prefix(&prefix).expect(&location).to_string();
    assert!(!registry.0.lock().unwrap().tickets.is_empty());

    let entered = client
        .get(format!("{base}{ENTER_PATH}?ticket={ticket}"))
        .header("host", &host)
        .send()
        .await
        .unwrap();
    assert_eq!(entered.status(), StatusCode::OK);
    let set_cookie = entered.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_string();
    let attributes: Vec<_> = set_cookie.split(';').map(str::trim).collect();
    assert!(attributes[0].starts_with("saturn_app="), "{set_cookie}");
    for required in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(attributes.contains(&required), "{set_cookie}");
    }
    assert!(
        !set_cookie.to_ascii_lowercase().contains("domain"),
        "{set_cookie}"
    );
    assert!(entered.text().await.unwrap().contains("url=/"));

    let replay = client
        .get(format!("{base}{ENTER_PATH}?ticket={ticket}"))
        .header("host", &host)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(replay.headers().get("set-cookie").is_none());

    Session {
        client,
        base,
        host,
        cookie: attributes[0].to_string(),
    }
}

#[tokio::test]
async fn app_origin_requires_a_ticketed_cookie_and_proxies_with_the_origin_policy() {
    let registry = DemoRegistry::default();
    let app_port = fixture_app().await;
    let id = target(&registry, app_port);
    let other = target(&registry, app_port);
    let session_key = Key::generate();
    let port = saturn(registry.clone(), session_key.clone()).await;
    let session = enter(port, &registry, &id).await;

    let locked = session.get("/", "").send().await.unwrap();
    assert_eq!(locked.status(), StatusCode::FORBIDDEN);
    let grant = format!("{{\"app\":\"{id}\",\"exp\":9999999999}}");
    let mut jar = cookie::CookieJar::new();
    jar.signed_mut(&session_key).add(Cookie::new(COOKIE, grant));
    let session_signed = jar.get(COOKIE).unwrap();
    let wrong_key = session
        .get("/", &format!("{COOKIE}={}", session_signed.value()))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_key.status(), StatusCode::FORBIDDEN, "session key");
    let worker = session
        .get("/sw.js", &session.cookie)
        .header("service-worker", "script")
        .send()
        .await
        .unwrap();
    assert_eq!(worker.status(), StatusCode::FORBIDDEN);
    assert_eq!(worker.headers()["x-content-type-options"], "nosniff");
    let forged = session
        .get(
            "/",
            &format!("{COOKIE}={{\"app\":\"{id}\",\"exp\":9999999999}}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let api = session.get("/api/v1/secret", &session.cookie).send().await;
    assert_ne!(api.unwrap().text().await.unwrap(), "saturn-api");

    let page = session.get("/", &session.cookie).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page.headers().get_all("content-security-policy");
    assert_eq!(csp.iter().count(), 1, "app CSP replaced, not merged");
    assert_eq!(
        csp.iter().next().unwrap(),
        content_security_policy(&id, Some(port)).as_str()
    );
    assert_eq!(page.headers()["x-content-type-options"], "nosniff");
    assert_eq!(page.headers()["cross-origin-opener-policy"], "same-origin");
    assert!(page.text().await.unwrap().contains("type=\"module\""));

    let echo: serde_json::Value = session
        .get("/echo", &format!("{}; mine=1", session.cookie))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo["cookie"], "mine=1", "capability never reaches the app");
    assert_eq!(echo["host"], session.host.as_str());
    assert_eq!(echo["saturn"], false);

    let cookies = session
        .get("/cookies", &session.cookie)
        .send()
        .await
        .unwrap();
    let set: Vec<_> = cookies
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert_eq!(set, ["mine=1; Path=/; HttpOnly"]);

    let other_host = session
        .client
        .get(format!("{}/", session.base))
        .header("host", format!("app-{other}.localhost:{port}"))
        .header("cookie", &session.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        other_host.status(),
        StatusCode::FORBIDDEN,
        "cookie is per app"
    );
}

#[tokio::test]
async fn app_origin_streams_sse_and_bridges_websocket_upgrades() {
    let registry = DemoRegistry::default();
    let id = target(&registry, fixture_app().await);
    let port = saturn(registry.clone(), Key::generate()).await;
    let session = enter(port, &registry, &id).await;

    let mut sse = session.get("/sse", &session.cookie).send().await.unwrap();
    assert_eq!(sse.headers()["content-type"], "text/event-stream");
    let chunk = tokio::time::timeout(Duration::from_secs(5), sse.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&chunk).contains("data: tick"));

    let mut request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", session.host.parse().unwrap());
    headers.insert("cookie", session.cookie.parse().unwrap());
    headers.insert("sec-websocket-protocol", "vite-hmr".parse().unwrap());
    let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "vite-hmr");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text("hi".into()))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply.into_text().unwrap().as_str(), "echo:hi");

    let mut unauthorized = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    unauthorized
        .headers_mut()
        .insert("host", session.host.parse().unwrap());
    assert!(tokio_tungstenite::connect_async(unauthorized)
        .await
        .is_err());
}

#[tokio::test]
async fn disabled_or_remote_previews_keep_the_opaque_viewer() {
    let registry = DemoRegistry::default();
    let id = target(&registry, 1);
    let viewer = |app_origin: Option<Key>, host: &'static str| {
        let registry = registry.clone();
        let id = id.clone();
        async move {
            routes::<DemoState>()
                .with_state(DemoState {
                    registry,
                    api_base: "/api/v1".into(),
                    app_origin,
                })
                .oneshot(
                    axum::http::Request::get(format!("/demos/{id}/view"))
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    use tower::ServiceExt;
    for (key, host) in [
        (None, "localhost:8080"),
        (Some(Key::generate()), "saturn.tailnet.ts.net"),
    ] {
        let response = viewer(key, host).await;
        assert_eq!(response.status(), StatusCode::OK, "{host}");
        assert!(response.headers().get("location").is_none());
    }
    assert!(registry.0.lock().unwrap().tickets.is_empty());
    let redirected = viewer(Some(Key::generate()), "localhost:8080").await;
    assert_eq!(redirected.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn app_hosts_without_the_feature_are_refused() {
    let registry = DemoRegistry::default();
    let id = target(&registry, 1);
    let response = serve(
        &registry,
        None,
        id.clone(),
        Some(8080),
        axum::http::Request::get("/").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
