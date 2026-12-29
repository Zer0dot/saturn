//! Host-only Tailscale Serve backend; never mount its socket into the guest.

use anyhow::{bail, ensure, Context, Result};
use http_body_util::{combinators::BoxBody, BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderMap, HeaderValue, HOST, ORIGIN};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, UnixListener};

const PROOF: &str = "x-saturn-tailnet-proof";
type Body = BoxBody<Bytes, hyper::Error>;

pub(crate) struct Policy {
    origin: String,
    authority: HeaderValue,
    https_port: u16,
    upstream: SocketAddr,
    proof: HeaderValue,
}

pub(crate) struct Identity {
    addresses: Vec<IpAddr>,
    dns_name: String,
}

impl Identity {
    pub(crate) fn parse(raw: &[u8]) -> Result<Self> {
        let status: serde_json::Value = serde_json::from_slice(raw)?;
        ensure!(
            status["BackendState"] == "Running",
            "Tailscale is not running"
        );
        let node = &status["Self"];
        ensure!(node["Online"] == true, "Tailscale node is offline");
        let addresses: Vec<IpAddr> = node["TailscaleIPs"]
            .as_array()
            .context("Tailscale self addresses unavailable")?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .context("invalid Tailscale address")?
                    .parse()
                    .map_err(Into::into)
            })
            .collect::<Result<_>>()?;
        ensure!(
            !addresses.is_empty() && addresses.iter().all(tailnet_address),
            "invalid Tailscale self addresses"
        );
        let dns_name = node["DNSName"]
            .as_str()
            .context("Tailscale DNS name unavailable")?
            .trim_end_matches('.')
            .to_string();
        ensure!(!dns_name.is_empty(), "Tailscale DNS name unavailable");
        Ok(Self {
            addresses,
            dns_name,
        })
    }

    fn permits(&self, headers: &HeaderMap) -> bool {
        if headers.contains_key("tailscale-funnel-request")
            || single(headers, "tailscale-user-login").is_none_or(str::is_empty)
        {
            return false;
        }
        single(headers, "x-forwarded-for")
            .and_then(|source| source.parse::<IpAddr>().ok())
            .is_some_and(|source| {
                tailnet_address(&source)
                    && self
                        .addresses
                        .iter()
                        .any(|own| own.is_ipv4() == source.is_ipv4())
                    && !self.addresses.contains(&source)
            })
    }
}

fn tailnet_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => u32::from(*address) & 0xffc00000 == 0x64400000,
        IpAddr::V6(address) => address.octets()[..6] == [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0],
    }
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

async fn identity() -> Result<Identity> {
    let output = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new("tailscale")
            .args(["status", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Tailscale status timed out")??;
    ensure!(output.status.success(), "Tailscale status unavailable");
    Identity::parse(&output.stdout).map_err(|_| anyhow::anyhow!("Tailscale identity unavailable"))
}

fn response(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    response
}

impl Policy {
    pub(crate) fn new(origin: &str, port: u16, token: &str) -> Result<Self> {
        ensure!(
            token.len() >= 32,
            "Boot Saturn before starting tailnet ingress"
        );
        let url = reqwest::Url::parse(origin)?;
        ensure!(
            url.scheme() == "https",
            "Tailnet ingress requires an HTTPS external base URL"
        );
        let authority = origin
            .strip_prefix("https://")
            .context("invalid public origin")?
            .parse()?;
        let proof =
            hex::encode(Sha256::digest(format!("saturn-tailnet-ingress\0{token}"))).parse()?;
        Ok(Self {
            origin: origin.into(),
            authority,
            https_port: url.port_or_known_default().context("missing HTTPS port")?,
            upstream: ([127, 0, 0, 1], port).into(),
            proof,
        })
    }

    fn permits(&self, identity: &Identity, headers: &HeaderMap) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.origin) else {
            return false;
        };
        if url.host_str() != Some(identity.dns_name.as_str()) || !identity.permits(headers) {
            return false;
        }
        if headers.contains_key(ORIGIN) && single(headers, "origin") != Some(self.origin.as_str()) {
            return false;
        }
        true
    }

    async fn forward(&self, mut request: Request<Incoming>) -> Result<Response<Body>> {
        if request.uri().scheme().is_some() || request.uri().authority().is_some() {
            return Ok(response(StatusCode::BAD_REQUEST));
        }
        // Never let caller hop-by-hop names remove the injected authority proof.
        let upgrade = single(request.headers(), "upgrade") == Some("websocket");
        if !upgrade {
            strip_connection_headers(request.headers_mut());
        } else if single(request.headers(), "connection")
            .is_none_or(|v| !v.eq_ignore_ascii_case("upgrade"))
        {
            return Ok(response(StatusCode::BAD_REQUEST));
        }
        request.headers_mut().insert(HOST, self.authority.clone());
        request.headers_mut().insert(PROOF, self.proof.clone());
        for name in [
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "tailscale-user-login",
            "tailscale-user-name",
            "tailscale-user-profile-pic",
        ] {
            request.headers_mut().remove(name);
        }
        let downstream = upgrade.then(|| hyper::upgrade::on(&mut request));
        let stream = TcpStream::connect(self.upstream).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let mut upstream = sender.send_request(request).await?;
        if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
            let Some(downstream) = downstream else {
                bail!("unexpected upstream upgrade")
            };
            let upstream = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                if let Ok((downstream, upstream)) = tokio::try_join!(downstream, upstream) {
                    let _ = tokio::io::copy_bidirectional(
                        &mut TokioIo::new(downstream),
                        &mut TokioIo::new(upstream),
                    )
                    .await;
                }
            });
        } else {
            strip_connection_headers(upstream.headers_mut());
        }
        Ok(upstream.map(BodyExt::boxed))
    }
}

fn strip_connection_headers(headers: &mut HeaderMap) {
    let names: Vec<_> = headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(|name| name.trim().to_string()))
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

pub(crate) fn bind(path: &Path) -> Result<UnixListener> {
    let parent = path.parent().context("invalid tailnet socket path")?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(parent)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            }
        })?;
    let metadata = std::fs::symlink_metadata(parent)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.permissions().mode() & 0o777 == 0o700,
        "Tailnet socket directory must be owner-only (0700)"
    );
    let listener = UnixListener::bind(path)
        .context("Tailnet socket is unavailable; stop the old proxy and remove its stale socket")?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(crate) async fn handle(
    policy: &Policy,
    request: Request<Incoming>,
    identity: Result<Identity>,
) -> Response<Body> {
    if !identity.is_ok_and(|identity| policy.permits(&identity, request.headers())) {
        return response(StatusCode::FORBIDDEN);
    }
    policy
        .forward(request)
        .await
        .unwrap_or_else(|_| response(StatusCode::BAD_GATEWAY))
}

pub fn run(origin: &str, port: u16, token: &str, run_dir: &Path) -> Result<()> {
    let policy = Arc::new(Policy::new(origin, port, token)?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let current = identity().await?;
            ensure!(
                reqwest::Url::parse(origin)?.host_str() == Some(current.dns_name.as_str()),
                "External base URL must match this Tailscale node"
            );
            std::fs::create_dir_all(run_dir)?;
            let metadata = std::fs::symlink_metadata(run_dir)?;
            ensure!(
                metadata.is_dir()
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.permissions().mode() & 0o022 == 0,
                "Tailnet runtime directory must be owned by this user and not writable by others"
            );
            let path = run_dir.join("tailnet").join("serve.sock");
            let listener = bind(&path)?;
            println!(
                "Protected tailnet backend ready. In another terminal: tailscale serve --https={} unix:{}",
                policy.https_port, path.display()
            );
            loop {
                let (stream, _) = listener.accept().await?;
                let policy = policy.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                        let policy = policy.clone();
                        async move {
                            let result = handle(&policy, request, identity().await).await;
                            Ok::<_, Infallible>(result)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> serde_json::Value {
        serde_json::json!({"BackendState":"Running", "Self": {
            "Online":true, "DNSName":"saturn.tail.test.",
            "TailscaleIPs":["100.101.102.103", "fd7a:115c:a1e0::1"]
        }})
    }

    fn peer(source: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "tailscale-user-login",
            "human@example.test".parse().unwrap(),
        );
        headers.insert("x-forwarded-for", source.parse().unwrap());
        headers
    }

    #[test]
    fn only_remote_human_tailnet_nodes_are_authorized() {
        let identity = Identity::parse(&serde_json::to_vec(&status()).unwrap()).unwrap();
        let policy = Policy::new("https://saturn.tail.test", 8080, &"a".repeat(64)).unwrap();
        for source in ["100.64.0.1", "100.127.255.254", "fd7a:115c:a1e0::2"] {
            assert!(policy.permits(&identity, &peer(source)), "{source}");
        }
        for source in [
            "100.101.102.103",
            "fd7a:115c:a1e0::1",
            "127.0.0.1",
            "::1",
            "192.0.2.1",
            "100.63.255.255",
            "100.128.0.1",
            "100.65.0.1, 100.66.0.1",
            "::ffff:100.101.102.103",
        ] {
            assert!(!policy.permits(&identity, &peer(source)), "{source}");
        }
        for name in ["tailscale-funnel-request", "origin"] {
            let mut headers = peer("100.65.0.1");
            headers.insert(name, "hostile".parse().unwrap());
            assert!(!policy.permits(&identity, &headers));
        }
        for name in ["tailscale-user-login", "x-forwarded-for"] {
            let mut headers = peer("100.65.0.1");
            headers.append(name, "duplicate".parse().unwrap());
            assert!(!policy.permits(&identity, &headers));
            headers.remove(name);
            assert!(!policy.permits(&identity, &headers));
        }
        let mut headers = peer("100.65.0.1");
        headers.insert("origin", policy.origin.parse().unwrap());
        headers.insert("x-forwarded-host", "evil.example".parse().unwrap());
        assert!(policy.permits(&identity, &headers));
        let other = Policy::new("https://other.tail.test", 8080, &"a".repeat(64)).unwrap();
        assert!(!other.permits(&identity, &peer("100.65.0.1")));
    }

    #[test]
    fn serve_listener_uses_the_configured_https_port() {
        for (origin, port) in [
            ("https://saturn.tail.test", 443),
            ("https://saturn.tail.test:8443", 8443),
        ] {
            assert_eq!(
                Policy::new(origin, 8080, &"a".repeat(64))
                    .unwrap()
                    .https_port,
                port
            );
        }
    }

    #[test]
    fn missing_or_offline_identity_fails_closed() {
        for (field, value) in [
            ("BackendState", serde_json::json!("Stopped")),
            ("Self", serde_json::json!({})),
            ("Self", serde_json::json!({"Online":false})),
        ] {
            let mut invalid = status();
            invalid[field] = value;
            assert!(Identity::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
        for addresses in [
            serde_json::json!([]),
            serde_json::json!(["192.0.2.1"]),
            serde_json::json!(["invalid"]),
        ] {
            let mut invalid = status();
            invalid["Self"]["TailscaleIPs"] = addresses;
            assert!(Identity::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
    }

    #[test]
    fn socket_rejects_shared_directory() {
        let path = std::env::temp_dir().join(format!(
            "saturn-tailnet-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bind(&path.join("serve.sock")).is_err());
        std::fs::remove_dir(path).unwrap();
    }

    #[tokio::test]
    async fn real_http_streams_and_upgrades_without_exposing_the_proof() {
        use http_body_util::Full;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "a".repeat(64);
        let policy = Arc::new(Policy::new("https://saturn.tail.test", port, &token).unwrap());
        let expected = policy.proof.clone();
        let upstream = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let expected = expected.clone();
                tokio::spawn(async move {
                    let service =
                        hyper::service::service_fn(move |mut request: Request<Incoming>| {
                            let expected = expected.clone();
                            async move {
                                assert_eq!(request.headers()[HOST], "saturn.tail.test");
                                assert_eq!(request.headers()[PROOF], expected);
                                assert!(!request.headers().contains_key("tailscale-user-login"));
                                assert!(!request.headers().contains_key("x-forwarded-for"));
                                let mut response = response(StatusCode::OK);
                                if request.uri().path() == "/api/v1/ws" {
                                    let upgraded = hyper::upgrade::on(&mut request);
                                    tokio::spawn(async move {
                                        let mut stream = TokioIo::new(upgraded.await.unwrap());
                                        let mut buffer = [0; 4];
                                        stream.read_exact(&mut buffer).await.unwrap();
                                        stream.write_all(&buffer).await.unwrap();
                                    });
                                    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                                    response
                                        .headers_mut()
                                        .insert("upgrade", "websocket".parse().unwrap());
                                    response
                                        .headers_mut()
                                        .insert("connection", "upgrade".parse().unwrap());
                                } else {
                                    *response.body_mut() =
                                        Full::new(Bytes::from_static(b"data: ready\n\n"))
                                            .map_err(|never| match never {})
                                            .boxed();
                                    response.headers_mut().insert(
                                        "content-type",
                                        "text/event-stream".parse().unwrap(),
                                    );
                                }
                                Ok::<_, Infallible>(response)
                            }
                        });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = proxy_listener.local_addr().unwrap();
        let proxy = tokio::spawn(async move {
            loop {
                let (stream, _) = proxy_listener.accept().await.unwrap();
                let policy = policy.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let policy = policy.clone();
                        async move { Ok::<_, Infallible>(policy.forward(request).await.unwrap()) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });
        for path in ["/api/v1/events", "/api/v1/demos/example/http"] {
            let stream = TcpStream::connect(address).await.unwrap();
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .unwrap();
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let response = sender
                .send_request(
                    Request::builder()
                        .uri(path)
                        .header(HOST, "localhost")
                        .header(PROOF, "forged")
                        .header("connection", "x-saturn-tailnet-proof")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(PROOF));
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "data: ready\n\n"
            );
        }
        let stream = TcpStream::connect(address).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let mut response = sender
            .send_request(
                Request::builder()
                    .uri("/api/v1/ws")
                    .header(HOST, "localhost")
                    .header("connection", "upgrade")
                    .header("upgrade", "websocket")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut stream = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());
        stream.write_all(b"ping").await.unwrap();
        let mut echoed = [0; 4];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut echoed))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&echoed, b"ping");
        upstream.abort();
        proxy.abort();
    }
}
