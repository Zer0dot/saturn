mod common;

use axum::body::Body;
use axum::http::{HeaderName, Method, Request, StatusCode};
use axum::Router;
use common::{get_req, json_req, req, test_app, Api, Reply, TEST_OPERATOR_TOKEN};
use serde_json::{json, Value};

async fn send(app: &Router, request: Request<Body>) -> Reply {
    Api::anon(app).send(request).await
}

/// `request` with each header set, replacing any value already there.
fn with(mut request: Request<Body>, headers: &[(&str, &str)]) -> Request<Body> {
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    request
}

/// The `name=value` pair of the response's `Set-Cookie`.
#[track_caller]
fn pair(reply: &Reply) -> String {
    let header = reply.header("set-cookie");
    header.split(';').next().unwrap().to_string()
}

/// Asserts `status` and that the response set no cookie.
#[track_caller]
fn refused(reply: &Reply, status: StatusCode, why: &str) {
    assert_eq!(reply.status, status, "{why}: {}", reply.text);
    assert!(reply.headers.get("set-cookie").is_none(), "{why}");
}

fn signed(name: &str, value: &Value) -> String {
    let mut jar = cookie::CookieJar::new();
    jar.signed_mut(&common::test_session_key())
        .add(cookie::Cookie::new(name.to_string(), value.to_string()));
    format!("{name}={}", jar.get(name).unwrap().value())
}

fn tailnet_proof() -> String {
    use sha2::{Digest, Sha256};
    let seed = format!("saturn-tailnet-ingress\0{TEST_OPERATOR_TOKEN}");
    hex::encode(Sha256::digest(seed))
}

fn exchange_req(identity: &str, token: &str) -> Request<Body> {
    let body = json!({ "token": token });
    json_req(Method::POST, "/api/v1/operator/session", identity, &body)
}

async fn exchange(app: &Router, identity: &str, token: &str) -> Reply {
    send(app, exchange_req(identity, token)).await
}

async fn login_only(app: &Router) -> String {
    let body = json!({ "display_name": "human", "existing": true });
    let reply = send(app, json_req(Method::POST, "/api/v1/login", "", &body)).await;
    let identity = pair(&reply);
    reply.is(StatusCode::OK);
    identity
}

async fn human_cookie(app: &Router) -> String {
    let identity = login_only(app).await;
    let reply = exchange(app, &identity, TEST_OPERATOR_TOKEN).await;
    let operator = pair(&reply);
    reply.is(StatusCode::NO_CONTENT);
    format!("{identity}; {operator}")
}

#[tokio::test]
async fn agent_mintable_login_has_no_runtime_authority() {
    let (app, pool) = test_app().await;
    let identity = login_only(&app).await;
    for (method, path) in [
        (Method::GET, "/api/v1/graph"),
        (Method::GET, "/api/v1/events"),
        (Method::PUT, "/api/v1/events/subscriptions"),
        (Method::GET, "/api/v1/provider-keys"),
        (Method::GET, "/api/v1/settings/tool-approval"),
        (Method::PUT, "/api/v1/settings/tool-approval"),
        (Method::GET, "/api/v1/settings/authorization"),
        (Method::PUT, "/api/v1/settings/authorization"),
        (Method::GET, "/api/v1/canvas/export"),
        (Method::GET, "/api/v1/files/secret.txt"),
        (Method::GET, "/api/v1/auth/github/status"),
        (Method::POST, "/api/v1/agents"),
        (Method::POST, "/api/v1/dispatcher/pause"),
        (Method::POST, "/api/v1/canvas/import"),
    ] {
        send(&app, req(method, path, &identity))
            .await
            .code(StatusCode::FORBIDDEN, "human_authority_required");
    }
    assert!(saturn::db::list_agents(&pool, None, false)
        .await
        .unwrap()
        .is_empty());
    let wrong = exchange(&app, &identity, "agent-chosen-token").await;
    refused(&wrong, StatusCode::FORBIDDEN, "wrong token");
}

#[tokio::test]
async fn genuine_operator_browser_can_read_and_administer_over_http() {
    let (app, _) = test_app().await;
    let identity = login_only(&app).await;
    let exchanged = exchange(&app, &identity, TEST_OPERATOR_TOKEN).await;
    let header = exchanged.header("set-cookie");
    assert!(header.contains("HttpOnly"));
    assert!(header.contains("SameSite=Lax"));
    assert!(header.contains("Path=/api/v1"));
    assert!(!header.contains("Secure"));
    assert!(!header.contains(TEST_OPERATOR_TOKEN));
    let authority = Api::new(&app, &format!("{identity}; {}", pair(&exchanged)));
    authority.get("/api/v1/graph").await.ok();
    authority
        .call(Method::POST, "/api/v1/dispatcher/pause", None)
        .await
        .ok();
    let status = authority.get("/api/v1/dispatcher/status").await;
    assert_eq!(status.body["paused"], true);
    let get_exchange = send(&app, get_req("/api/v1/operator/session", &identity)).await;
    assert_eq!(get_exchange.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn opaque_cross_origin_and_originless_mutations_cannot_use_human_cookie() {
    let (app, _) = test_app().await;
    let authority = human_cookie(&app).await;
    for (method, origin, site) in [
        (Method::GET, Some("null"), None),
        (Method::POST, Some("null"), None),
        (Method::POST, Some("https://evil.example"), None),
        (Method::GET, Some("http://localhost:9999"), None),
        (Method::POST, Some("https://localhost"), None),
        (Method::POST, None, None),
        (Method::GET, None, Some("cross-site")),
        (Method::GET, None, Some("same-site")),
    ] {
        let path = if method == Method::GET {
            "/api/v1/graph"
        } else {
            "/api/v1/dispatcher/pause"
        };
        let mut request = req(method, path, &authority);
        let headers = request.headers_mut();
        headers.remove("origin");
        if let Some(origin) = origin {
            headers.insert("origin", origin.parse().unwrap());
        }
        if let Some(site) = site {
            headers.insert("sec-fetch-site", site.parse().unwrap());
        }
        let reply = send(&app, request).await;
        let why = format!("{origin:?} {site:?}");
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{why}");
        let credentials = reply.headers.get("access-control-allow-credentials");
        assert!(credentials.is_none(), "{why}");
        assert_eq!(reply.body["code"], "management_origin_required", "{why}");
    }
    let status = send(&app, get_req("/api/v1/dispatcher/status", &authority)).await;
    assert_eq!(status.body["paused"], false);
}

#[tokio::test]
async fn capability_exchange_rejects_foreign_origins_even_with_correct_token() {
    let (app, _) = test_app().await;
    for origin in ["null", "https://evil.example", "http://localhost:1234"] {
        let request = with(exchange_req("", TEST_OPERATOR_TOKEN), &[("origin", origin)]);
        refused(&send(&app, request).await, StatusCode::FORBIDDEN, origin);
    }
}

#[tokio::test]
async fn capability_is_bound_to_origin_and_operator_secret_rotation() {
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let authority = human_cookie(&app).await;
    let alternate = with(
        get_req("/api/v1/graph", &authority),
        &[
            ("host", "other.example"),
            ("origin", "http://other.example"),
        ],
    );
    assert_eq!(send(&app, alternate).await.status, StatusCode::FORBIDDEN);
    let mut rotated = (*state.config).clone();
    rotated.selfhost.operator_token =
        Some("rotated_token_0000000000000000000000000000000000".into());
    let mut state = state;
    state.config = std::sync::Arc::new(rotated);
    let rotated = saturn::api::router(state);
    let reply = send(&rotated, get_req("/api/v1/graph", &authority)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn expired_and_forged_operator_cookies_are_not_authority() {
    let (app, _) = test_app().await;
    let identity = login_only(&app).await;
    let expired = json!({
        "origin": "http://localhost", "expires": 0, "token_hash": "irrelevant"
    });
    for operator in [
        "saturn_operator=forged".to_string(),
        signed("saturn_operator", &expired),
    ] {
        let request = get_req("/api/v1/graph", &format!("{identity}; {operator}"));
        assert_eq!(send(&app, request).await.status, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn unproved_forwarding_headers_cannot_change_the_management_origin() {
    let (app, _) = test_app().await;
    for header in ["x-forwarded-proto", "x-saturn-external-proto"] {
        let request = with(
            exchange_req("", TEST_OPERATOR_TOKEN),
            &[("origin", "https://localhost"), (header, "https")],
        );
        refused(&send(&app, request).await, StatusCode::FORBIDDEN, header);
    }
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn proven_server_https_policy_sets_secure_without_authorizing_anonymous_identity() {
    const PROOF: &str = "operator_https_edge_proof_000000000000";
    let mut config = common::test_config();
    config.tenant.edge_proof = Some(PROOF.into());
    let (app, _) = common::test_app_with_config(config).await;
    let proven = [
        ("origin", "https://localhost"),
        ("x-saturn-external-proto", "https"),
        ("x-saturn-edge-proof", PROOF),
    ];
    let request = with(exchange_req("", TEST_OPERATOR_TOKEN), &proven);
    let request = with(request, &[("x-forwarded-proto", "http")]);
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert!(reply.header("set-cookie").contains("Secure"));
    let request = with(get_req("/api/v1/graph", &pair(&reply)), &proven);
    assert_eq!(send(&app, request).await.status, StatusCode::UNAUTHORIZED);
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn proven_metadata_must_be_single_and_canonical_even_for_originless_reads() {
    const PROOF: &str = "operator_canonical_edge_proof_0000000000";
    let mut config = common::test_config();
    config.tenant.edge_proof = Some(PROOF.into());
    let (app, state) = common::test_app_with_config_and_state(config).await;
    drop(app);
    // The production router, not compatibility auto-header test middleware.
    let app = saturn::api::router(state);
    let signed = common::mint_signed_session_cookie("google:metadata-human");
    let identity = signed.split(';').next().unwrap();
    for values in [
        vec!["HTTPS"],
        vec!["https,http"],
        vec!["https "],
        vec![""],
        vec!["https", "http"],
    ] {
        let mut request = Request::builder()
            .uri("/api/v1/graph")
            .header("host", "tenant.test")
            .header("cookie", identity)
            .header("x-saturn-edge-proof", PROOF);
        for value in &values {
            request = request.header("x-saturn-external-proto", *value);
        }
        let reply = send(&app, request.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{values:?}");
    }
    for hosts in [
        vec!["tenant.test/foreign"],
        vec!["tenant.test:443"],
        vec!["tenant.test", "foreign.test"],
    ] {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/dispatcher/pause")
            .header("origin", "https://tenant.test")
            .header("cookie", identity)
            .header("x-saturn-edge-proof", PROOF)
            .header("x-saturn-external-proto", "https");
        for host in &hosts {
            request = request.header("host", *host);
        }
        let reply = send(&app, request.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{hosts:?}");
    }
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn configured_edge_and_genuine_signed_human_session_preserve_hosted_access() {
    let mut config = common::test_config();
    config.tenant.owner = Some("google:human".into());
    config.tenant.edge_proof = Some("edge_proof_00000000000000000000000000".into());
    let (app, _) = common::test_app_with_config(config).await;
    let signed = common::mint_signed_session_cookie("google:human");
    let identity = signed.split(';').next().unwrap();
    let request = with(
        get_req("/api/v1/graph", identity),
        &[(
            "x-saturn-edge-proof",
            "edge_proof_00000000000000000000000000",
        )],
    );
    assert_eq!(send(&app, request).await.status, StatusCode::OK);
    let unproved = send(&app, get_req("/api/v1/graph", identity)).await;
    assert_eq!(unproved.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn public_name_login_rejects_opaque_origin_without_issuing_identity() {
    let (app, _) = test_app().await;
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/login")
        .header("host", "localhost")
        .header("origin", "null")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"display_name":"injected"}"#))
        .unwrap();
    refused(
        &send(&app, request).await,
        StatusCode::FORBIDDEN,
        "null origin",
    );
}

#[tokio::test]
async fn tailnet_proof_is_scoped_to_managed_open_auth_and_keeps_origin_and_identity_gates() {
    let proof = tailnet_proof();
    let tailnet = [("host", "tailnet.test"), ("origin", "https://tailnet.test")];
    for managed in [false, true] {
        let mut config = common::test_config();
        config.selfhost.managed_vm = managed;
        config.api.external_base_url = Some("https://tailnet.test".into());
        let (app, _) = common::test_app_with_config(config).await;
        let body = json!({"display_name":"Alice"});
        let login = with(json_req(Method::POST, "/api/v1/login", "", &body), &tailnet);
        let login = send(&app, login).await;
        let identity = pair(&login);
        login.is(StatusCode::OK);
        let named = if managed && !cfg!(feature = "hosted") {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        for (authority, origin, expected) in [
            (identity.as_str(), "https://tailnet.test", named),
            ("", "https://tailnet.test", StatusCode::UNAUTHORIZED),
            (
                identity.as_str(),
                "https://evil.example",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let request = with(
                req(Method::GET, "/api/v1/graph", authority),
                &[
                    ("host", "tailnet.test"),
                    ("origin", origin),
                    ("x-saturn-tailnet-proof", &proof),
                ],
            );
            let reply = send(&app, request).await;
            assert_eq!(reply.status, expected, "{managed} {origin}");
        }
        let mut duplicate = with(req(Method::GET, "/api/v1/graph", &identity), &tailnet);
        for _ in 0..2 {
            duplicate
                .headers_mut()
                .append("x-saturn-tailnet-proof", proof.parse().unwrap());
        }
        assert_eq!(send(&app, duplicate).await.status, StatusCode::FORBIDDEN);
    }
}

#[cfg(not(feature = "hosted"))]
mod local_canvas {
    use super::*;
    use common::{exec, test_app_on_user_store, test_config};
    use saturn::config::Config;
    use saturn::db;
    use sha2::{Digest, Sha256};

    const HANDOFF: &str = "/api/v1/operator/canvas-session";
    const ROTATED: &str = "rotated_operator_token_for_canvas_test_0000000000";

    type Refusal = (StatusCode, &'static str);
    const HUMAN: Refusal = (StatusCode::FORBIDDEN, "human_authority_required");
    const ORIGIN: Refusal = (StatusCode::FORBIDDEN, "management_origin_required");
    const UNAUTHORIZED: Refusal = (StatusCode::UNAUTHORIZED, "unauthorized");
    const NOT_MEMBER: Refusal = (StatusCode::FORBIDDEN, "not_canvas_member");
    const INVALID_INVITE: Refusal = (StatusCode::NOT_FOUND, "invalid_invite");

    struct Host {
        dir: tempfile::TempDir,
        config: Config,
        root: Router,
        registry: db::SqlitePool,
        alice: db::User,
        bob: db::User,
        a: db::Canvas,
        b: db::Canvas,
        launcher: String,
    }

    impl Host {
        async fn new() -> Self {
            Self::local(false).await
        }

        async fn local(native: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config();
            config.selfhost.managed_vm = !native;
            config.selfhost.native = native;
            config.api.external_base_url = Some("https://tailnet.example".into());
            let (root, state) = test_app_on_user_store(
                config.clone(),
                dir.path(),
                &dir.path().join("user.db"),
                "default",
            )
            .await;
            let registry = state.pool;
            let alice = db::create_user(&registry, "alice").await.unwrap();
            let bob = db::create_user(&registry, "bob").await.unwrap();
            let a = db::create_canvas(&registry, "First", &alice.id)
                .await
                .unwrap();
            let b = db::create_canvas(&registry, "Second", &alice.id)
                .await
                .unwrap();
            // The launcher establishes the existing authority before login.
            let root_grant = exchange(&root, "", TEST_OPERATOR_TOKEN).await;
            let launcher = pair(&root_grant);
            root_grant.is(StatusCode::NO_CONTENT);
            Self {
                dir,
                config,
                root,
                registry,
                alice,
                bob,
                a,
                b,
                launcher,
            }
        }

        async fn child(&self, canvas: &db::Canvas, rotated: bool) -> Router {
            let mut cfg = self.config.clone();
            cfg.api.path_prefix = canvas.path();
            if rotated {
                cfg.selfhost.operator_token = Some(ROTATED.into());
            }
            test_app_on_user_store(
                cfg,
                self.dir.path(),
                &self.dir.path().join("user.db"),
                &canvas.id,
            )
            .await
            .0
        }

        fn with_launcher(&self, user: &db::User) -> String {
            format!("{}; {}", self::identity(user), self.launcher)
        }

        async fn handoff(&self, cookies: &str, body: Value) -> Reply {
            send(&self.root, json_req(Method::POST, HANDOFF, cookies, &body)).await
        }
    }

    fn identity(user: &db::User) -> String {
        format!("saturn_user={}", user.id)
    }

    fn with_grant(user: &db::User, grant: &str) -> String {
        format!("{}; {grant}", identity(user))
    }

    async fn me(app: &Router, prefix: &str, cookies: &str) -> Reply {
        send(app, get_req(&format!("{prefix}/api/v1/me"), cookies)).await
    }

    #[track_caller]
    fn no_grant(reply: &Reply, (status, code): Refusal, why: &str) {
        refused(reply, status, why);
        assert_eq!(reply.body["code"], code, "{why}");
    }

    #[tokio::test]
    async fn default_authority_delegates_to_only_the_registered_member_and_target_path() {
        check_delegation(Host::new().await).await;
    }

    #[tokio::test]
    async fn native_launcher_delegates_only_to_the_registered_member_and_target_path() {
        check_delegation(Host::local(true).await).await;
    }

    async fn check_delegation(host: Host) {
        let a = host.child(&host.a, false).await;
        let b = host.child(&host.b, false).await;
        let (a_path, b_path) = (host.a.path(), host.b.path());
        let alice = identity(&host.alice);
        let root = host.with_launcher(&host.alice);
        let bob_root = host.with_launcher(&host.bob);
        let target = json!({"canvas_id":host.a.id});
        assert_eq!(me(&host.root, "", &root).await.status, StatusCode::OK);
        for (reply, refusal, why) in [
            (me(&a, &a_path, &root).await, HUMAN, "root grant on child"),
            (
                host.handoff(&alice, target.clone()).await,
                HUMAN,
                "identity without launcher",
            ),
            (
                host.handoff(&host.launcher, target.clone()).await,
                UNAUTHORIZED,
                "launcher without identity",
            ),
            (
                host.handoff(&bob_root, target.clone()).await,
                NOT_MEMBER,
                "non-member",
            ),
        ] {
            no_grant(&reply, refusal, why);
        }
        for missing in ["default", "not-registered", "../escape", "", "other/path"] {
            let reply = host.handoff(&root, json!({"canvas_id":missing})).await;
            let why = format!("unknown canvas {missing:?}");
            no_grant(&reply, (StatusCode::NOT_FOUND, "unknown_canvas"), &why);
        }
        let raw = host.handoff(&root, target.clone()).await;
        assert_eq!(raw.status, StatusCode::NO_CONTENT, "{}", raw.text);
        let set_cookie = raw.header("set-cookie");
        assert!(set_cookie.starts_with("saturn_canvas_operator="));
        assert!(set_cookie.contains(&format!("Path={a_path}/api/v1")));
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Lax"));
        assert!(!set_cookie.contains(TEST_OPERATOR_TOKEN));
        let authority = pair(&raw);
        let scoped = with_grant(&host.alice, &authority);
        let me_on_a = me(&a, &a_path, &scoped).await.ok();
        assert_eq!(me_on_a["id"], host.alice.id);
        for (reply, refusal, why) in [
            (me(&host.root, "", &scoped).await, HUMAN, "grant on root"),
            (
                me(&b, &b_path, &scoped).await,
                HUMAN,
                "grant on other canvas",
            ),
            (
                me(&a, &a_path, &authority).await,
                UNAUTHORIZED,
                "grant without identity",
            ),
        ] {
            no_grant(&reply, refusal, why);
        }
        let nested = json_req(
            Method::POST,
            &format!("{a_path}{HANDOFF}"),
            &scoped,
            &target,
        );
        assert_eq!(send(&a, nested).await.status, StatusCode::NOT_FOUND);
        let foreign = [
            "https://elsewhere.example",
            "null",
            "https://localhost",
            "http://localhost:9001",
        ];
        for origin in foreign {
            let request = json_req(Method::POST, HANDOFF, &root, &target);
            let request = with(request, &[("origin", origin)]);
            no_grant(&send(&host.root, request).await, ORIGIN, origin);
        }
        let mut request = json_req(Method::POST, HANDOFF, &root, &target);
        request.headers_mut().remove("origin");
        no_grant(&send(&host.root, request).await, ORIGIN, "originless");
    }

    #[tokio::test]
    async fn delegated_authority_is_checked_against_current_identity_membership_origin_and_credential(
    ) {
        let host = Host::new().await;
        let a = host.child(&host.a, false).await;
        let path = host.a.path();
        let raw = host
            .handoff(
                &host.with_launcher(&host.alice),
                json!({"canvas_id":host.a.id}),
            )
            .await;
        assert_eq!(raw.status, StatusCode::NO_CONTENT, "{}", raw.text);
        let scoped = pair(&raw);
        let alice = with_grant(&host.alice, &scoped);
        let sql = "INSERT INTO us.canvas_members(canvas_id,user_id,role,added_at) VALUES (?,?,'member',0)";
        exec(&host.registry, sql, &[&host.a.id, &host.bob.id]).await;
        // Both are members: a different login must still not use Alice's grant.
        let bob = me(&a, &path, &with_grant(&host.bob, &scoped)).await;
        no_grant(&bob, HUMAN, "another member's login");
        let loopback = with(
            get_req(&format!("{path}/api/v1/me"), &alice),
            &[("host", "127.0.0.1"), ("origin", "http://127.0.0.1")],
        );
        no_grant(&send(&a, loopback).await, HUMAN, "other origin");
        let rotated = host.child(&host.a, true).await;
        no_grant(&me(&rotated, &path, &alice).await, HUMAN, "rotated token");

        let token_hash = hex::encode(Sha256::digest(TEST_OPERATOR_TOKEN));
        let expired = signed(
            "saturn_canvas_operator",
            &json!({
                "authority":{"origin":"http://localhost","expires":1,"token_hash":token_hash,"path_prefix":path},
                "canvas_id":host.a.id,"user_id":host.alice.id,
            }),
        );
        let reply = me(&a, &path, &with_grant(&host.alice, &expired)).await;
        no_grant(&reply, HUMAN, "expired grant");
        let expires = chrono::Utc::now().timestamp() + 300;
        let missing_user = signed(
            "saturn_canvas_operator",
            &json!({
                "authority":{"origin":"http://localhost","expires":expires,"token_hash":token_hash,"path_prefix":path},
                "canvas_id":host.a.id,
            }),
        );
        let reply = me(&a, &path, &with_grant(&host.alice, &missing_user)).await;
        no_grant(&reply, HUMAN, "grant without user");

        // A stale child can still have an orphan membership row. The grant
        // must not reopen it if the registry itself no longer knows the id.
        let sql = "DELETE FROM us.canvases WHERE id = ?";
        exec(&host.registry, sql, &[&host.a.id]).await;
        no_grant(&me(&a, &path, &alice).await, HUMAN, "deleted canvas");
    }

    #[tokio::test]
    async fn default_operator_redeems_an_invite_before_issuing_a_grant_without_changing_tailnet() {
        let host = Host::new().await;
        let a = host.child(&host.a, false).await;
        let invite = db::create_canvas_invite(&host.registry, &host.a.id, &host.alice.id)
            .await
            .unwrap()
            .unwrap();
        let bob = identity(&host.bob);
        let bob_root = host.with_launcher(&host.bob);
        let path = host.a.path();
        let body = json!({"canvas_id":host.a.id,"invite":invite.token});
        let other_canvas = json!({"canvas_id":host.b.id,"invite":invite.token});
        for (reply, refusal, why) in [
            (
                host.handoff(&bob, body.clone()).await,
                HUMAN,
                "invite without launcher",
            ),
            (
                host.handoff(&bob_root, other_canvas).await,
                INVALID_INVITE,
                "invite for another canvas",
            ),
        ] {
            no_grant(&reply, refusal, why);
        }
        let role = || db::canvas_role(&host.registry, &host.a.id, &host.bob.id);
        assert_eq!(role().await.unwrap(), None);
        let granted = host.handoff(&bob_root, body.clone()).await;
        assert_eq!(granted.status, StatusCode::NO_CONTENT, "{}", granted.text);
        assert_eq!(role().await.unwrap().as_deref(), Some("member"));
        let reused = host.handoff(&bob_root, body).await;
        no_grant(&reused, INVALID_INVITE, "redeemed invite");
        let granted = with_grant(&host.bob, &pair(&granted));
        assert_eq!(me(&a, &path, &granted).await.status, StatusCode::OK);
        let proof = tailnet_proof();
        let tailnet = |request: Request<Body>| {
            with(
                request,
                &[
                    ("host", "tailnet.example"),
                    ("origin", "https://tailnet.example"),
                    ("x-saturn-tailnet-proof", &proof),
                ],
            )
        };
        let me_path = format!("{path}/api/v1/me");
        let request = tailnet(get_req(&me_path, &bob));
        assert_eq!(send(&a, request).await.status, StatusCode::OK);
        let target = json!({"canvas_id":host.a.id});
        let request = tailnet(json_req(Method::POST, HANDOFF, &bob, &target));
        no_grant(&send(&host.root, request).await, HUMAN, "tailnet handoff");
        assert_eq!(
            db::remove_canvas_member(&host.registry, &host.a.id, &host.bob.id)
                .await
                .unwrap(),
            db::RemoveMember::Removed
        );
        let reply = me(&a, &path, &granted).await;
        no_grant(&reply, NOT_MEMBER, "removed member's grant");
        let reply = send(&a, tailnet(get_req(&me_path, &bob))).await;
        no_grant(&reply, NOT_MEMBER, "removed member over tailnet");
    }
}

const APP_HOST: &str = "app-0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a.localhost";

fn browser_req(
    method: Method,
    path: &str,
    host: &str,
    cookie: &str,
    origin: Option<&str>,
    site: Option<&str>,
) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
        .header("cookie", cookie)
        .header("content-type", "application/json");
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    if let Some(site) = site {
        request = request.header("sec-fetch-site", site);
    }
    request
        .body(Body::from(
            json!({"display_name": "app", "existing": true}).to_string(),
        ))
        .unwrap()
}

#[tokio::test]
async fn saturn_session_cookies_are_host_only_so_app_hosts_never_receive_them() {
    let (app, _) = test_app().await;
    let body = json!({ "display_name": "human", "existing": true });
    let login = send(&app, json_req(Method::POST, "/api/v1/login", "", &body)).await;
    let identity = login.header("set-cookie");
    let operator = exchange(&app, &pair(&login), TEST_OPERATOR_TOKEN).await;
    let operator = operator.header("set-cookie");
    for header in [identity, operator] {
        let lowered = header.to_ascii_lowercase();
        assert!(!lowered.contains("domain"), "{header}");
        assert!(lowered.contains("httponly"), "{header}");
    }
    #[cfg(feature = "hosted")]
    assert!(identity.starts_with("__Host-saturn_session="));
    #[cfg(not(feature = "hosted"))]
    assert!(identity.starts_with("saturn_user="));
}

#[tokio::test]
async fn app_origins_cannot_drive_or_read_the_saturn_api() {
    use tower::ServiceExt;
    let mut config = common::test_config();
    config.selfhost.native = true;
    let (app, pool) = common::test_app_with_config(config).await;
    let authority = human_cookie(&app).await;
    let app_origin = format!("http://{APP_HOST}:8080");
    for (origin, site) in [
        (Some(app_origin.as_str()), Some("same-site")),
        (Some(app_origin.as_str()), Some("cross-site")),
        (Some(app_origin.as_str()), None),
        (None, Some("same-site")),
    ] {
        for (method, path) in [
            (Method::POST, "/api/v1/agents"),
            (Method::POST, "/api/v1/dispatcher/pause"),
            (Method::POST, "/api/v1/login"),
            (Method::GET, "/api/v1/graph"),
            (Method::GET, "/api/v1/demos/x/view"),
        ] {
            let request = browser_req(method, path, "localhost:8080", &authority, origin, site);
            let reply = send(&app, request).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path} {site:?}");
            let code = &reply.body["code"];
            assert_eq!(code, "management_origin_required", "{path} {site:?}");
        }
    }
    let app_host = format!("{APP_HOST}:8080");
    for host in [
        app_host.as_str(),
        "foo.localhost:8080",
        "LOCALHOST.localhost",
    ] {
        for (method, path) in [
            (Method::GET, "/api/v1/graph"),
            (Method::POST, "/api/v1/agents"),
            (Method::GET, "/health"),
        ] {
            let origin = format!("http://{host}");
            let request = browser_req(
                method,
                path,
                host,
                &authority,
                Some(&origin),
                Some("same-origin"),
            );
            let response = app.clone().oneshot(request).await.unwrap();
            assert!(
                matches!(
                    response.status(),
                    StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
                ),
                "{host}{path}"
            );
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            assert!(serde_json::from_slice::<Value>(&body).is_err());
        }
    }
    assert!(saturn::db::list_agents(&pool, None, false)
        .await
        .unwrap()
        .is_empty());
}

#[cfg(not(feature = "hosted"))]
#[tokio::test]
async fn a_planted_second_identity_cookie_is_unauthenticated() {
    let (app, _) = test_app().await;
    let authority = human_cookie(&app).await;
    Api::new(&app, &authority).get("/api/v1/me").await.ok();
    let planted = format!("saturn_user=planted; {authority}");
    let reply = Api::new(&app, &planted).get("/api/v1/me").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}
