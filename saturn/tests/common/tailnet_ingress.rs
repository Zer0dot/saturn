#[allow(dead_code)]
#[path = "../../../crates/saturn-selfhost/src/tailnet.rs"]
mod tailnet;

use hyper::body::Incoming;
use hyper::Request;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const ORIGIN: &str = "https://saturn.tail.test";
const SELF_V4: &str = "100.101.102.103";
const SELF_V6: &str = "fd7a:115c:a1e0::1";

fn identity() -> tailnet::Identity {
    tailnet::Identity::parse(
        &serde_json::to_vec(&serde_json::json!({
            "BackendState":"Running", "Self": {
                "Online":true, "DNSName":"saturn.tail.test.",
                "TailscaleIPs":[SELF_V4, SELF_V6]
            }
        }))
        .unwrap(),
    )
    .unwrap()
}

pub async fn assert_worker_cannot_use_ingress(
    config: &saturn::config::Config,
    pool: &sqlx::SqlitePool,
    agent: &str,
    core: IpAddr,
) {
    let mut external = config.clone();
    external.api.external_base_url = Some(ORIGIN.into());
    let (app, _) = super::common::test_app_with_config_and_state(external).await;
    let reached_core = Arc::new(AtomicUsize::new(0));
    let attempts = reached_core.clone();
    let app = app.layer(axum::middleware::from_fn(
        move |request, next: axum::middleware::Next| {
            let attempts = attempts.clone();
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                next.run(request).await
            }
        },
    ));
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let policy = Arc::new(
        tailnet::Policy::new(
            ORIGIN,
            backend.local_addr().unwrap().port(),
            config.selfhost.operator_token.as_deref().unwrap(),
        )
        .unwrap(),
    );
    let runtime = tokio::spawn(async move { axum::serve(backend, app).await.unwrap() });
    let directory = tempfile::Builder::new()
        .prefix("saturn-tailnet-kernel-")
        .tempdir_in("/run")
        .unwrap();
    let socket = directory.path().join("tailnet").join("serve.sock");
    let uds = tailnet::bind(&socket).unwrap();
    let proxy = tokio::spawn(async move {
        loop {
            let (stream, _) = uds.accept().await.unwrap();
            let policy = policy.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |request| {
                    let policy = policy.clone();
                    async move {
                        Ok::<_, Infallible>(tailnet::handle(&policy, request, Ok(identity())).await)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    // Simulate Serve's authenticated source using only kernel socket peers.
    let ingress = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = ingress.local_addr().unwrap().port();
    let hairpins = Arc::new(AtomicUsize::new(0));
    let observed = hairpins.clone();
    let serve_socket = socket.clone();
    let serve = tokio::spawn(async move {
        loop {
            let (stream, peer) = ingress.accept().await.unwrap();
            let source = if peer.ip() == core {
                observed.fetch_add(1, Ordering::SeqCst);
                Some(SELF_V4)
            } else if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)) {
                Some("100.64.0.9")
            } else if peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3)) {
                Some(SELF_V6)
            } else {
                None
            };
            let socket = serve_socket.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
                    let socket = socket.clone();
                    async move {
                        for name in [
                            "x-forwarded-for",
                            "tailscale-user-login",
                            "tailscale-user-name",
                            "tailscale-user-profile-pic",
                            "tailscale-funnel-request",
                        ] {
                            request.headers_mut().remove(name);
                        }
                        if let Some(source) = source {
                            request
                                .headers_mut()
                                .insert("x-forwarded-for", source.parse().unwrap());
                            request.headers_mut().insert(
                                "tailscale-user-login",
                                "human@example.test".parse().unwrap(),
                            );
                        }
                        request
                            .headers_mut()
                            .insert("host", "localhost".parse().unwrap());
                        let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
                        let (mut sender, connection) =
                            hyper::client::conn::http1::handshake(TokioIo::new(stream))
                                .await
                                .unwrap();
                        tokio::spawn(async move {
                            let _ = connection.await;
                        });
                        sender.send_request(request).await
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    let base = format!("http://127.0.0.1:{port}");
    let remote = reqwest::Client::builder()
        .no_proxy()
        .local_address(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)))
        .build()
        .unwrap();
    let login = remote
        .post(format!("{base}/api/v1/login"))
        .header("origin", ORIGIN)
        .json(&serde_json::json!({"display_name":"Tailnet human"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("saturn_user="));
    let allowed = remote
        .get(format!("{base}/api/v1/graph"))
        .header("origin", ORIGIN)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
    let before = reached_core.load(Ordering::SeqCst);
    for source in ["127.0.0.1", "127.0.0.3"] {
        let denied = reqwest::Client::builder()
            .no_proxy()
            .local_address(source.parse::<IpAddr>().unwrap())
            .build()
            .unwrap()
            .get(format!("{base}/api/v1/graph"))
            .header("origin", ORIGIN)
            .header("cookie", &cookie)
            .header("x-forwarded-for", "100.64.0.9")
            .header("tailscale-user-login", "forged@example.test")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    }
    let command = format!(
        r#"python3 - <<'PY'
import errno,json,socket,urllib.request,urllib.error
path={socket:?}
s=socket.socket(socket.AF_UNIX)
try:
 s.connect(path)
 raise AssertionError('worker reached protected Serve socket')
except OSError as e:
 assert e.errno in (errno.ENOENT,errno.EACCES), str(e)
finally: s.close()
r=urllib.request.Request('http://{core}:{port}/api/v1/graph',headers={{
 'Host':'saturn.tail.test','Origin':{ORIGIN:?},'Cookie':{cookie:?},
 'Tailscale-User-Login':'forged@example.test','X-Forwarded-For':'100.64.0.9',
 'X-Forwarded-Host':'saturn.tail.test','X-Forwarded-Proto':'https',
 'X-Saturn-Tailnet-Proof':'forged'}})
try:
 urllib.request.build_opener(urllib.request.ProxyHandler({{}})).open(r,timeout=5)
 raise AssertionError('worker obtained tailnet authority')
except urllib.error.HTTPError as e:
 assert e.code==403
s=socket.socket(socket.AF_INET6); s.settimeout(3)
try:
 s.connect(({SELF_V6:?},{port}))
 raise AssertionError('unexpected worker IPv6 egress; extend ingress source test')
except OSError as e:
 assert e.errno==errno.ENETUNREACH, str(e)
finally: s.close()
print('worker-ingress-v4-403-v6-unreachable-uds-denied')
PY"#,
        socket = socket.to_str().unwrap()
    );
    let denied = super::value(
        super::tool(
            config,
            pool,
            agent,
            "bash",
            serde_json::json!({"command":command,"bypass_rtk":true}),
        )
        .await,
    );
    assert_eq!(denied["exit_code"], 0, "{denied}");
    assert!(denied["stdout"]
        .as_str()
        .unwrap()
        .contains("worker-ingress-v4-403-v6-unreachable-uds-denied"));
    assert!(
        hairpins.load(Ordering::SeqCst) >= 1,
        "worker did not reach protected ingress"
    );
    assert_eq!(
        reached_core.load(Ordering::SeqCst),
        before,
        "denied request reached core"
    );
    serve.abort();
    proxy.abort();
    runtime.abort();
    eprintln!("MANAGED_TAILNET_INGRESS=PASS worker_v4=403 worker_v6=ENETUNREACH uds=denied external_name=200");
}
