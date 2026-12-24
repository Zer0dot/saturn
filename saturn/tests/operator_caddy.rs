//! Effective shipped Caddy -> production authentication router regression.
//! Exercises the HTTP hop plus real disposable TLS termination in front of
//! shipped HTTP Caddy configurations. No live Fly/Tailscale service is contacted.
mod common;
#[cfg(all(unix, not(feature = "hosted")))]
#[allow(dead_code)]
#[path = "../../crates/saturn-selfhost/src/tailnet.rs"]
mod tailnet;

use reqwest::{Client, Response, StatusCode};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const CONFIGS: [&str; 3] = ["Caddyfile", "Caddyfile.prod", "docker/Caddyfile"];
const HOST: &str = "tenant.test";
#[cfg(feature = "hosted")]
const PROOF: &str = "actual_caddy_edge_proof_000000000000000000";

struct Fixture {
    caddy: Child,
    api: tokio::task::JoinHandle<()>,
    base: String,
    log: PathBuf,
    _directory: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.caddy.kill();
        let _ = self.caddy.wait();
        self.api.abort();
    }
}

impl Fixture {
    async fn start(config: &str, proto: Option<&str>, app: axum::Router) -> Self {
        let version = Command::new("caddy")
            .arg("version")
            .output()
            .expect("pinned Caddy 2.8.4 is required; run .github/scripts/install-test-caddy.sh");
        assert!(version.status.success());
        assert_eq!(
            String::from_utf8_lossy(&version.stdout)
                .split_whitespace()
                .next(),
            Some("v2.8.4")
        );
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = upstream.local_addr().unwrap();
        let api = tokio::spawn(async move {
            axum::serve(upstream, app).await.unwrap();
        });
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        let directory = tempfile::tempdir().unwrap();
        let source = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join(config),
        )
        .unwrap();
        assert!(source.contains("header_up X-Saturn-External-Proto {$SATURN_EXTERNAL_PROTO:http}"));
        // Change only disposable listener/upstream bindings. The shipped
        // routing, origin-header policy and disabled admin remain effective.
        let original_site = if config == "docker/Caddyfile" {
            ":8080 {"
        } else {
            ":9000 {"
        };
        let adapted = source
            .replace(original_site, &format!(":{port} {{\n\tbind 127.0.0.1"))
            .replace("localhost:3000", &upstream_address.to_string());
        let path = directory.path().join("Caddyfile");
        std::fs::write(&path, adapted).unwrap();
        let log = directory.path().join("caddy.log");
        let mut command = Command::new("caddy");
        command
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(&path)
            .env_remove("SATURN_EXTERNAL_PROTO")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap());
        if let Some(proto) = proto {
            command.env("SATURN_EXTERNAL_PROTO", proto);
        }
        drop(reservation);
        let caddy = command.spawn().unwrap();
        let mut fixture = Self {
            caddy,
            api,
            base: format!("http://127.0.0.1:{port}"),
            log,
            _directory: directory,
        };
        for _ in 0..100 {
            if let Some(status) = fixture.caddy.try_wait().unwrap() {
                panic!(
                    "Caddy {config} exited {status}: {}",
                    std::fs::read_to_string(&fixture.log).unwrap()
                );
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                return fixture;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "Caddy {config} did not start: {}",
            std::fs::read_to_string(&fixture.log).unwrap()
        );
    }

    fn request(
        &self,
        client: &Client,
        method: reqwest::Method,
        path: &str,
        cookie: &str,
    ) -> reqwest::RequestBuilder {
        self.request_host(client, method, path, cookie, HOST)
    }

    fn request_host(
        &self,
        client: &Client,
        method: reqwest::Method,
        path: &str,
        cookie: &str,
        host: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}{path}", self.base))
            .header("host", host)
            .header("cookie", cookie)
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn cookie(response: &Response) -> String {
    response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_shipped_proxy_preserves_local_http_and_refuses_forwarding_spoofs() {
    let client = client();
    for config in CONFIGS {
        let (_compat, state) = common::test_app_with_config_and_state(common::test_config()).await;
        let fixture = Fixture::start(config, None, saturn::api::router(state)).await;
        let login = fixture
            .request(&client, reqwest::Method::POST, "/api/v1/login", "")
            .header("origin", "http://tenant.test")
            .json(&serde_json::json!({"display_name":"local-human", "existing":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK, "{config}");
        let identity = cookie(&login);
        let denied = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                &identity,
            )
            .header("origin", "http://tenant.test")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "name-only {config}");
        let exchange = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/operator/session",
                &identity,
            )
            .header("origin", "http://tenant.test")
            .json(&serde_json::json!({"token":common::TEST_OPERATOR_TOKEN}))
            .send()
            .await
            .unwrap();
        assert_eq!(exchange.status(), StatusCode::NO_CONTENT, "{config}");
        let set_cookie = exchange
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("HttpOnly") && !set_cookie.contains("Secure"));
        let human = format!("{identity}; {}", cookie(&exchange));
        for (label, origin) in [
            ("opaque", "null"),
            ("foreign", "https://foreign.test"),
            ("spoofed_https", "https://tenant.test"),
        ] {
            let denied = fixture
                .request(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/dispatcher/pause",
                    &human,
                )
                .header("origin", origin)
                .header("x-forwarded-proto", "https")
                .header("x-saturn-external-proto", "https")
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{label} {config}");
        }
        let missing_origin = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                &human,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(
            missing_origin.status(),
            StatusCode::FORBIDDEN,
            "missing_origin {config}"
        );
        let accepted = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                &human,
            )
            .header("origin", "http://tenant.test")
            .header("x-forwarded-proto", "https")
            .header("x-saturn-external-proto", "https")
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK, "local_http {config}");
    }
}

#[cfg(feature = "hosted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_shipped_proxy_accepts_proven_https_human_over_http_hop_only() {
    let client = client();
    for config in CONFIGS {
        let mut configuration = common::test_config();
        configuration.tenant.owner = Some("google:edge-human".into());
        configuration.tenant.edge_proof = Some(PROOF.into());
        let (_compat, state) = common::test_app_with_config_and_state(configuration).await;
        let fixture = Fixture::start(config, Some("https"), saturn::api::router(state)).await;
        // Signed edge identity ONLY: no synthetic operator capability cookie.
        let signed = common::mint_signed_session_cookie("google:edge-human");
        let identity = signed.split(';').next().unwrap();
        for (label, origin, proof) in [
            ("opaque", Some("null"), Some(PROOF)),
            ("foreign", Some("https://foreign.test"), Some(PROOF)),
            ("originless", None, Some(PROOF)),
            ("missing_proof", Some("https://tenant.test"), None),
            (
                "wrong_proof",
                Some("https://tenant.test"),
                Some("wrong-proof"),
            ),
            ("spoofed_protocol", Some("http://tenant.test"), Some(PROOF)),
        ] {
            let mut denied = fixture
                .request(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/dispatcher/pause",
                    identity,
                )
                .header("x-forwarded-proto", "http")
                .header("x-saturn-external-proto", "http");
            if let Some(origin) = origin {
                denied = denied.header("origin", origin);
            }
            if let Some(proof) = proof {
                denied = denied.header("x-saturn-edge-proof", proof);
            }
            let denied = denied.send().await.unwrap();
            assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{label} {config}");
        }
        let no_identity = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                "",
            )
            .header("origin", "https://tenant.test")
            .header("x-saturn-edge-proof", PROOF)
            .send()
            .await
            .unwrap();
        assert_eq!(
            no_identity.status(),
            StatusCode::UNAUTHORIZED,
            "no_identity {config}"
        );
        let login = fixture
            .request(&client, reqwest::Method::POST, "/api/v1/login", "")
            .header("origin", "https://tenant.test")
            .header("x-saturn-edge-proof", PROOF)
            .json(&serde_json::json!({"display_name":"agent-name"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            login.status(),
            StatusCode::FORBIDDEN,
            "tenant_name_login {config}"
        );
        let accepted = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                identity,
            )
            .header("origin", "https://tenant.test")
            .header("x-saturn-edge-proof", PROOF)
            .header("x-forwarded-proto", "http")
            .header("x-saturn-external-proto", "http")
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK, "proven_https {config}");
        let replay = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/resume",
                identity,
            )
            .header("origin", "https://tenant.test")
            .header(
                "fly-replay-src",
                format!("instance=test;region=iad;state={PROOF}"),
            )
            .header("x-forwarded-proto", "http")
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK, "fly_replay_https {config}");
        let manifest = fixture
            .request(
                &client,
                reqwest::Method::GET,
                "/api/v1/auth/github/app/new",
                identity,
            )
            .header("origin", "https://tenant.test")
            .header("x-saturn-edge-proof", PROOF)
            .header("x-forwarded-proto", "http")
            .header("x-saturn-external-proto", "http")
            .send()
            .await
            .unwrap();
        assert_eq!(manifest.status(), StatusCode::OK, "https_manifest {config}");
        let manifest = manifest.text().await.unwrap();
        assert!(
            manifest.contains("https://tenant.test/api/v1/auth/github/callback"),
            "{config}: {manifest}"
        );
        assert!(
            !manifest.contains("http://tenant.test/api/v1/auth/github/callback"),
            "{config}: {manifest}"
        );
        let exchange = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/operator/session",
                identity,
            )
            .header("origin", "https://tenant.test")
            .header("x-saturn-edge-proof", PROOF)
            .json(&serde_json::json!({"token":common::TEST_OPERATOR_TOKEN}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            exchange.status(),
            StatusCode::NO_CONTENT,
            "https_exchange {config}"
        );
        assert!(exchange
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Secure"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_selfhost_https_and_launcher_http_work_without_edge_proof() {
    let client = client();
    for config in CONFIGS {
        let mut configuration = common::test_config();
        configuration.api.external_base_url = Some(" HTTPS://Tenant.test:443/ ".into());
        let (_compat, state) = common::test_app_with_config_and_state(configuration).await;
        // Caddy sends HTTP server policy and overwrites caller metadata. The
        // remote HTTPS origin comes ONLY from the fixed API configuration.
        let fixture = Fixture::start(config, None, saturn::api::router(state)).await;
        let login = fixture
            .request(&client, reqwest::Method::POST, "/api/v1/login", "")
            .header("origin", "https://tenant.test")
            .header("x-forwarded-proto", "http")
            .header("x-saturn-external-proto", "http")
            .json(&serde_json::json!({"display_name":"remote-human", "existing":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK, "https_login {config}");
        let identity = cookie(&login);
        let name_only = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                &identity,
            )
            .header("origin", "https://tenant.test")
            .send()
            .await
            .unwrap();
        assert_eq!(
            name_only.status(),
            StatusCode::FORBIDDEN,
            "name_only {config}"
        );
        let exchange = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/operator/session",
                &identity,
            )
            .header("origin", "https://tenant.test")
            .header("x-forwarded-proto", "http")
            .header("x-saturn-external-proto", "http")
            .json(&serde_json::json!({"token":common::TEST_OPERATOR_TOKEN}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            exchange.status(),
            StatusCode::NO_CONTENT,
            "https_exchange {config}"
        );
        let attributes = exchange
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            attributes.contains("Secure") && attributes.contains("HttpOnly"),
            "{config}"
        );
        let remote_human = format!("{identity}; {}", cookie(&exchange));
        for (label, origin, host) in [
            ("opaque", Some("null"), HOST),
            ("foreign", Some("https://foreign.test"), HOST),
            ("originless", None, HOST),
            ("spoofed_http", Some("http://tenant.test"), HOST),
            ("foreign_host", Some("https://foreign.test"), "foreign.test"),
            (
                "noncanonical_host",
                Some("https://tenant.test"),
                "tenant.test:443",
            ),
            (
                "remote_cap_on_local",
                Some("http://localhost:9000"),
                "localhost:9000",
            ),
        ] {
            let mut denied = fixture
                .request_host(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/dispatcher/pause",
                    &remote_human,
                    host,
                )
                .header("x-forwarded-host", HOST)
                .header("x-forwarded-proto", "https")
                .header("x-saturn-external-proto", "https");
            if let Some(origin) = origin {
                denied = denied.header("origin", origin);
            }
            assert_eq!(
                denied.send().await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "{label} {config}"
            );
        }
        let accepted = fixture
            .request(
                &client,
                reqwest::Method::POST,
                "/api/v1/dispatcher/pause",
                &remote_human,
            )
            .header("origin", "https://tenant.test")
            .header("x-forwarded-proto", "http")
            .header("x-saturn-external-proto", "http")
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK, "remote_https {config}");
        let manifest = fixture
            .request(
                &client,
                reqwest::Method::GET,
                "/api/v1/auth/github/app/new",
                &remote_human,
            )
            .header("origin", "https://tenant.test")
            .send()
            .await
            .unwrap();
        assert_eq!(manifest.status(), StatusCode::OK, "https_manifest {config}");
        assert!(manifest
            .text()
            .await
            .unwrap()
            .contains("https://tenant.test/api/v1/auth/github/callback"));

        for host in ["localhost:9000", "127.0.0.1:9090", "[::1]:8080"] {
            let origin = format!("http://{host}");
            let exchange = fixture
                .request_host(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/operator/session",
                    &identity,
                    host,
                )
                .header("origin", &origin)
                .header("x-forwarded-proto", "https")
                .header("x-saturn-external-proto", "https")
                .json(&serde_json::json!({"token":common::TEST_OPERATOR_TOKEN}))
                .send()
                .await
                .unwrap();
            assert_eq!(
                exchange.status(),
                StatusCode::NO_CONTENT,
                "local_exchange {host} {config}"
            );
            let attributes = exchange
                .headers()
                .get("set-cookie")
                .unwrap()
                .to_str()
                .unwrap();
            assert!(
                attributes.contains("HttpOnly") && !attributes.contains("Secure"),
                "{host} {config}"
            );
            let local_human = format!("{identity}; {}", cookie(&exchange));
            let accepted = fixture
                .request_host(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/dispatcher/resume",
                    &local_human,
                    host,
                )
                .header("origin", &origin)
                .header("x-forwarded-proto", "https")
                .header("x-saturn-external-proto", "https")
                .send()
                .await
                .unwrap();
            assert_eq!(
                accepted.status(),
                StatusCode::OK,
                "local_http {host} {config}"
            );
            let wrong_origin = fixture
                .request(
                    &client,
                    reqwest::Method::POST,
                    "/api/v1/dispatcher/pause",
                    &local_human,
                )
                .header("origin", "https://tenant.test")
                .send()
                .await
                .unwrap();
            assert_eq!(
                wrong_origin.status(),
                StatusCode::FORBIDDEN,
                "local_cap_on_remote {host} {config}"
            );
        }
    }
}

/// Real TLS terminator with a per-fixture private CA. Nothing is installed in
/// system trust; reqwest validates the hostname and explicitly trusts this CA.
struct TlsFront {
    process: Child,
    origin: String,
    port: u16,
    root_ca: Vec<u8>,
    log: PathBuf,
    leaf: PathBuf,
    _proxy: Fixture,
    _directory: tempfile::TempDir,
}

impl Drop for TlsFront {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if std::thread::panicking() {
            eprintln!("TLS fixture diagnostics: {}", self.diagnostics());
        }
    }
}

fn tls_events(path: &Path) -> Vec<serde_json::Value> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = file.metadata().map(|metadata| metadata.len()) else {
        return Vec::new();
    };
    if file
        .seek(SeekFrom::Start(size.saturating_sub(16_384)))
        .is_err()
    {
        return Vec::new();
    }
    let mut tail = String::new();
    if file.take(16_384).read_to_string(&mut tail).is_err() {
        return Vec::new();
    }
    let mut events = Vec::new();
    for line in tail.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let logger = event["logger"].as_str().unwrap_or_default();
        if !(logger == "tls"
            || logger.starts_with("tls.")
            || logger.starts_with("pki.")
            || (logger == "http.stdlib"
                && event["msg"]
                    .as_str()
                    .is_some_and(|message| message.starts_with("http: TLS handshake error"))))
        {
            continue;
        }
        let mut safe = serde_json::Map::new();
        for key in [
            "level",
            "logger",
            "msg",
            "error",
            "identifier",
            "server_name",
            "on_demand",
            "cert_cache_fill",
        ] {
            if let Some(value) = event.get(key) {
                safe.insert(key.into(), value.clone());
            }
        }
        events.push(serde_json::Value::Object(safe));
    }
    events
}

impl TlsFront {
    fn diagnostics(&self) -> String {
        serde_json::to_string(&tls_events(&self.log)).unwrap()
    }

    async fn start(
        reservation: std::net::TcpListener,
        proxy: Fixture,
        edge_proof: Option<&str>,
    ) -> Self {
        let port = reservation.local_addr().unwrap().port();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("TLS.Caddyfile");
        let proof = edge_proof.map_or_else(
            || "header_up -X-Saturn-Edge-Proof\n".into(),
            |proof| format!("header_up X-Saturn-Edge-Proof {proof}\n"),
        );
        // On-demand issuance completes inside the first handshake, not after bind.
        std::fs::write(
            &path,
            format!(
                "{{\n admin off\n auto_https disable_redirects\n skip_install_trust\n\
             log default {{\n level DEBUG\n include tls pki http.stdlib\n }}\n}}\n\
             https://{HOST}:{port} {{\n bind 127.0.0.1\n tls internal {{\n on_demand\n }}\n\
             reverse_proxy {} {{\n header_up -Fly-Replay-Src\n {proof} }}\n}}\n",
                proxy.base
            ),
        )
        .unwrap();
        let log = directory.path().join("tls-caddy.log");
        let data = directory.path().join("data");
        let mut command = Command::new("caddy");
        command
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(&path)
            .env("HOME", directory.path().join("home"))
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .env_remove("SATURN_EXTERNAL_PROTO")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap());
        drop(reservation);
        let process = command.spawn().unwrap();
        let ca_path = data.join("caddy/pki/authorities/local/root.crt");
        let mut front = Self {
            process,
            origin: format!("https://{HOST}:{port}"),
            port,
            root_ca: Vec::new(),
            log,
            leaf: data.join("caddy/certificates/local/tenant.test/tenant.test.crt"),
            _proxy: proxy,
            _directory: directory,
        };
        for _ in 0..200 {
            if let Some(status) = front.process.try_wait().unwrap() {
                panic!("TLS Caddy exited {status}: {}", front.diagnostics());
            }
            if let Ok(ca) = std::fs::read(&ca_path) {
                if tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .is_ok()
                {
                    front.root_ca = ca;
                    return front;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("TLS Caddy did not become ready: {}", front.diagnostics());
    }

    fn client(&self, trust_fixture_ca: bool) -> Client {
        let mut client = Client::builder()
            .no_proxy()
            .tls_built_in_root_certs(false)
            .resolve(
                HOST,
                std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
            )
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5));
        if trust_fixture_ca {
            client =
                client.add_root_certificate(reqwest::Certificate::from_pem(&self.root_ca).unwrap());
        }
        client.build().unwrap()
    }

    fn request(&self, client: &Client, path: &str, identity: &str) -> reqwest::RequestBuilder {
        client
            .post(format!("{}{path}", self.origin))
            .header("cookie", identity)
    }

    async fn reject_foreign_requests(&self, client: &Client, identity: &str) {
        for (label, origin) in [
            ("opaque", Some("null")),
            ("foreign", Some("https://foreign.test")),
            ("missing_origin", None),
            (
                "spoofed_http",
                Some(format!("http://{HOST}:{}", self.port).as_str()),
            ),
            (
                "noncanonical_origin",
                Some(format!("HTTPS://Tenant.test:{}", self.port).as_str()),
            ),
        ] {
            let mut request = self
                .request(client, "/api/v1/dispatcher/pause", identity)
                .header("x-forwarded-proto", "http")
                .header("x-saturn-external-proto", "http")
                .header("x-forwarded-host", "foreign.test");
            if let Some(origin) = origin {
                request = request.header("origin", origin);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "TLS {label}"
            );
        }
    }
}

#[test]
fn tls_diagnostics_are_bounded_and_exclude_http_secrets() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tls.log");
    let expected = serde_json::json!({
        "level":"debug", "logger":"tls.handshake", "msg":"no certificate available",
        "server_name":HOST, "on_demand":false, "cert_cache_fill":0
    });
    let mut event = expected.clone();
    event["request"] = serde_json::json!({"headers":{"Cookie":"private-cookie"}});
    event["private_key"] = serde_json::json!("private-key");
    let http = serde_json::json!({
        "logger":"http.handlers.reverse_proxy", "msg":"upstream roundtrip",
        "request":{"headers":{"Cookie":"private-cookie"}}, "body":"private-token"
    });
    let http_error = serde_json::json!({
        "logger":"http.stdlib", "msg":"http: panic serving private-token"
    });
    std::fs::write(
        &path,
        format!(
            "{{\"logger\":\"tls\",\"msg\":\"old\"}}\n{}\n{http}\n{http_error}\n{event}\n",
            "x".repeat(16_384)
        ),
    )
    .unwrap();
    assert_eq!(tls_events(&path), vec![expected]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_tls_fixture_issues_on_first_handshake_before_http() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let requests = Arc::new(AtomicUsize::new(0));
    let observed = requests.clone();
    let app = axum::Router::new().route(
        "/api/v1/fixture",
        axum::routing::get(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                "certificate validated"
            }
        }),
    );
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = Fixture::start("docker/Caddyfile", None, app).await;
    let front = TlsFront::start(reservation, proxy, None).await;
    assert!(
        !front.leaf.exists(),
        "leaf must be issued by the first handshake"
    );
    let untrusted = front
        .client(false)
        .get(format!("{}/api/v1/fixture", front.origin))
        .send()
        .await
        .unwrap_err();
    assert!(
        format!("{untrusted:?}").contains("UnknownIssuer"),
        "{untrusted:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(front.leaf.is_file());
    assert!(
        tls_events(&front.log).iter().any(|event| {
            event["logger"] == "tls.on_demand" && event["msg"] == "obtaining new certificate"
        }),
        "{}",
        front.diagnostics()
    );
    let response = front
        .client(true)
        .get(format!("{}/api/v1/fixture", front.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "certificate validated");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_tls_to_shipped_http_proxy_authenticates_fixed_origin_selfhost() {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let mut config = common::test_config();
    config.api.external_base_url = Some(format!(" HTTPS://Tenant.test:{port}/ "));
    let (_compat, state) = common::test_app_with_config_and_state(config).await;
    let proxy = Fixture::start("docker/Caddyfile", None, saturn::api::router(state)).await;
    let front = TlsFront::start(reservation, proxy, None).await;
    // Negative control: the same genuine TLS endpoint is not trusted without
    // this fixture's generated CA. No danger_accept_invalid_* is used.
    let untrusted = front
        .client(false)
        .get(format!("{}/api/v1/me", front.origin))
        .send()
        .await
        .unwrap_err();
    assert!(
        format!("{untrusted:?}").contains("UnknownIssuer"),
        "{untrusted:?}"
    );
    let client = front.client(true);
    let login = front
        .request(&client, "/api/v1/login", "")
        .header("origin", &front.origin)
        .json(&serde_json::json!({"display_name":"tls-human", "existing":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let identity = cookie(&login);
    assert_eq!(
        front
            .request(&client, "/api/v1/dispatcher/pause", &identity)
            .header("origin", &front.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let exchange = front
        .request(&client, "/api/v1/operator/session", &identity)
        .header("origin", &front.origin)
        .header("x-forwarded-proto", "http")
        .header("x-saturn-external-proto", "http")
        .json(&serde_json::json!({"token":common::TEST_OPERATOR_TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(exchange.status(), StatusCode::NO_CONTENT);
    let attributes = exchange
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(attributes.contains("HttpOnly") && attributes.contains("Secure"));
    let human = format!("{identity}; {}", cookie(&exchange));
    front.reject_foreign_requests(&client, &human).await;
    let accepted = front
        .request(&client, "/api/v1/dispatcher/pause", &human)
        .header("origin", &front.origin)
        .header("x-forwarded-proto", "http")
        .header("x-saturn-external-proto", "http")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
}

#[cfg(feature = "hosted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_tls_edge_to_shipped_http_proxy_authenticates_signed_hosted_human() {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = common::test_config();
    config.tenant.owner = Some("google:tls-edge-human".into());
    config.tenant.edge_proof = Some(PROOF.into());
    let (_compat, state) = common::test_app_with_config_and_state(config).await;
    let proxy = Fixture::start(
        "docker/Caddyfile",
        Some("https"),
        saturn::api::router(state),
    )
    .await;
    let front = TlsFront::start(reservation, proxy, Some(PROOF)).await;
    let client = front.client(true);
    let signed = common::mint_signed_session_cookie("google:tls-edge-human");
    let identity = signed.split(';').next().unwrap();
    front.reject_foreign_requests(&client, identity).await;
    let accepted = front
        .request(&client, "/api/v1/dispatcher/pause", identity)
        .header("origin", &front.origin)
        .header("x-forwarded-proto", "http")
        .header("x-saturn-external-proto", "http")
        .header("x-saturn-edge-proof", "caller-wrong-proof")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let anonymous = front
        .request(&client, "/api/v1/dispatcher/pause", "")
        .header("origin", &front.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

#[cfg(all(unix, not(feature = "hosted")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_serve_socket_authorizes_name_login_but_denies_agent_hairpin() {
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::Arc;
    use tokio::net::{UnixListener, UnixStream};

    async fn request(
        socket: &Path,
        method: &str,
        path: &str,
        cookie: &str,
        source: Option<&str>,
        body: &str,
        extra: &[(&str, &str)],
    ) -> Response<Incoming> {
        let stream = UnixStream::connect(socket).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = connection.with_upgrades().await;
        });
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("origin", "https://saturn.tail.test")
            .header("content-type", "application/json")
            .header("cookie", cookie)
            .header("x-forwarded-host", "forged.example")
            .header("x-saturn-tailnet-proof", "forged");
        if let Some(source) = source {
            request = request
                .header("tailscale-user-login", "alice@example.test")
                .header("x-forwarded-for", source);
        }
        for (key, value) in extra {
            request = request.header(*key, *value);
        }
        sender
            .send_request(
                request
                    .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
                    .unwrap(),
            )
            .await
            .unwrap()
    }
    fn identity() -> tailnet::Identity {
        tailnet::Identity::parse(br#"{"BackendState":"Running","Self":{"Online":true,"DNSName":"saturn.tail.test.","TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"]}}"#).unwrap()
    }
    fn name_cookie(response: &Response<Incoming>) -> String {
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.starts_with("saturn_user="));
        assert!(!cookie.contains("saturn_operator"));
        cookie.split(';').next().unwrap().into()
    }

    let mut config = common::test_config();
    config.selfhost.managed_vm = true;
    config.api.external_base_url = Some("https://saturn.tail.test".into());
    let (_, state) = common::test_app_with_config_and_state(config).await;
    let events = state.events.clone();
    let fixture = Fixture::start("docker/Caddyfile", None, saturn::api::router(state)).await;
    let port = reqwest::Url::parse(&fixture.base).unwrap().port().unwrap();
    let policy = Arc::new(
        tailnet::Policy::new(
            "https://saturn.tail.test",
            port,
            common::TEST_OPERATOR_TOKEN,
        )
        .unwrap(),
    );
    let socket = fixture._directory.path().join("tailnet.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let proxy = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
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
                    .with_upgrades()
                    .await;
            });
        }
    });

    let anonymous = request(
        &socket,
        "GET",
        "/api/v1/me",
        "",
        Some("100.64.0.9"),
        "",
        &[],
    )
    .await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let login = request(
        &socket,
        "POST",
        "/api/v1/login",
        "",
        Some("100.64.0.9"),
        r#"{"display_name":"Alice"}"#,
        &[],
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = name_cookie(&login);
    let taken = request(
        &socket,
        "POST",
        "/api/v1/login",
        "",
        Some("100.64.0.9"),
        r#"{"display_name":"Alice"}"#,
        &[],
    )
    .await;
    assert_eq!(taken.status(), StatusCode::CONFLICT);
    let existing = request(
        &socket,
        "POST",
        "/api/v1/login",
        "",
        Some("fd7a:115c:a1e0::9"),
        r#"{"display_name":"Alice","existing":true}"#,
        &[],
    )
    .await;
    assert_eq!(existing.status(), StatusCode::OK);
    assert_eq!(name_cookie(&existing), cookie);
    for path in ["/api/v1/me", "/api/v1/graph"] {
        let response = request(&socket, "GET", path, &cookie, Some("100.64.0.9"), "", &[]).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(!response.headers().contains_key("x-saturn-tailnet-proof"));
    }
    let paused = request(
        &socket,
        "POST",
        "/api/v1/dispatcher/pause",
        &cookie,
        Some("100.64.0.9"),
        "",
        &[],
    )
    .await;
    assert_eq!(paused.status(), StatusCode::OK);
    let mut stream = request(
        &socket,
        "GET",
        "/api/v1/events",
        &cookie,
        Some("100.64.0.9"),
        "",
        &[],
    )
    .await;
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(stream.headers()["content-type"], "text/event-stream");
    events.emit(saturn::events::SystemEvent::DispatcherResumed {});
    // A proxy may join the two events into one body frame.
    let mut received = String::new();
    while !received.contains("dispatcher.resumed") {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.body_mut().frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        received += std::str::from_utf8(frame.data_ref().unwrap()).unwrap();
    }
    assert!(received.starts_with("event: stream.reset\n"), "{received}");
    for source in [
        None,
        Some("100.101.102.103"),
        Some("fd7a:115c:a1e0::1"),
        Some("127.0.0.1"),
        Some("192.0.2.1"),
    ] {
        let denied = request(&socket, "GET", "/api/v1/graph", &cookie, source, "", &[]).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{source:?}");
    }
    for extra in [
        vec![("tailscale-funnel-request", "?1")],
        vec![("tailscale-user-login", "forged@example.test")],
        vec![("x-forwarded-for", "100.64.0.10")],
        vec![("origin", "https://evil.example")],
    ] {
        let denied = request(
            &socket,
            "GET",
            "/api/v1/graph",
            &cookie,
            Some("100.64.0.9"),
            "",
            &extra,
        )
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }
    let direct = client()
        .get(format!("{}/api/v1/graph", fixture.base))
        .header("host", "saturn.tail.test")
        .header("origin", "https://saturn.tail.test")
        .header("cookie", &cookie)
        .header("tailscale-user-login", "alice@example.test")
        .header("x-forwarded-for", "100.64.0.9")
        .header("x-forwarded-proto", "https")
        .header("x-saturn-tailnet-proof", "forged")
        .send()
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        direct.json::<serde_json::Value>().await.unwrap()["code"],
        "human_authority_required"
    );
    proxy.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vm_proxy_sends_every_app_host_path_to_the_saturn_gate() {
    let client = client();
    let mut config = common::test_config();
    config.selfhost.managed_vm = true;
    let (_compat, state) = common::test_app_with_config_and_state(config).await;
    let fixture = Fixture::start("docker/Caddyfile", None, saturn::api::router(state)).await;
    let port = fixture.base.rsplit(':').next().unwrap().to_string();
    let app = format!("app-0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a.localhost:{port}");
    for path in ["/", "/ws", "/api/v1/me", "/health", "/c/x/api/v1/me"] {
        let response = fixture
            .request_host(&client, reqwest::Method::GET, path, "", &app)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("This app preview is private"));
    }
    let other = fixture
        .request_host(
            &client,
            reqwest::Method::GET,
            "/api/v1/me",
            "",
            &format!("foo.localhost:{port}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
}
