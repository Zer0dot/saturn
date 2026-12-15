mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use common::{body_json, get_req, json_req, req, test_app, TEST_OPERATOR_TOKEN};
use tower::ServiceExt;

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

async fn login_only(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/login",
            "",
            &serde_json::json!({ "display_name": "human", "existing": true }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    cookie(&response)
}

async fn exchange(app: &Router, identity: &str, token: &str) -> Response {
    app.clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/operator/session",
            identity,
            &serde_json::json!({ "token": token }),
        ))
        .await
        .unwrap()
}

async fn human_cookie(app: &Router) -> String {
    let identity = login_only(app).await;
    let response = exchange(app, &identity, TEST_OPERATOR_TOKEN).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    format!("{identity}; {}", cookie(&response))
}

#[tokio::test]
async fn agent_mintable_login_has_no_runtime_authority() {
    let (app, pool) = test_app().await;
    let identity = login_only(&app).await;
    for (method, path) in [
        (Method::GET, "/api/v1/graph"),
        (Method::GET, "/api/v1/events"),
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
        let response = app
            .clone()
            .oneshot(req(method, path, &identity))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            body_json(response).await["code"],
            "human_authority_required"
        );
    }
    assert!(saturn::db::list_agents(&pool, None, false)
        .await
        .unwrap()
        .is_empty());
    let wrong = exchange(&app, &identity, "agent-chosen-token").await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    assert!(wrong.headers().get("set-cookie").is_none());
}

#[tokio::test]
async fn genuine_operator_browser_can_read_and_administer_over_http() {
    let (app, _) = test_app().await;
    let identity = login_only(&app).await;
    let exchanged = exchange(&app, &identity, TEST_OPERATOR_TOKEN).await;
    let header = exchanged
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(header.contains("HttpOnly"));
    assert!(header.contains("SameSite=Lax"));
    assert!(header.contains("Path=/api/v1"));
    assert!(!header.contains("Secure"));
    assert!(!header.contains(TEST_OPERATOR_TOKEN));
    let authority = format!("{identity}; {}", cookie(&exchanged));
    let graph = app
        .clone()
        .oneshot(get_req("/api/v1/graph", &authority))
        .await
        .unwrap();
    assert_eq!(graph.status(), StatusCode::OK);
    let pause = app
        .clone()
        .oneshot(req(Method::POST, "/api/v1/dispatcher/pause", &authority))
        .await
        .unwrap();
    assert_eq!(pause.status(), StatusCode::OK);
    let status = app
        .clone()
        .oneshot(get_req("/api/v1/dispatcher/status", &authority))
        .await
        .unwrap();
    assert_eq!(body_json(status).await["paused"], true);
    let get_exchange = app
        .oneshot(get_req("/api/v1/operator/session", &identity))
        .await
        .unwrap();
    assert_eq!(get_exchange.status(), StatusCode::METHOD_NOT_ALLOWED);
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
        request.headers_mut().remove("origin");
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
        }
        if let Some(site) = site {
            request
                .headers_mut()
                .insert("sec-fetch-site", site.parse().unwrap());
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{origin:?} {site:?}"
        );
        assert!(response
            .headers()
            .get("access-control-allow-credentials")
            .is_none());
        assert_eq!(
            body_json(response).await["code"],
            "management_origin_required"
        );
    }
    let status = app
        .oneshot(get_req("/api/v1/dispatcher/status", &authority))
        .await
        .unwrap();
    assert_eq!(body_json(status).await["paused"], false);
}

#[tokio::test]
async fn capability_exchange_rejects_foreign_origins_even_with_correct_token() {
    let (app, _) = test_app().await;
    for origin in ["null", "https://evil.example", "http://localhost:1234"] {
        let mut request = json_req(
            Method::POST,
            "/api/v1/operator/session",
            "",
            &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }),
        );
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(response.headers().get("set-cookie").is_none());
    }
}

#[tokio::test]
async fn capability_is_bound_to_origin_and_operator_secret_rotation() {
    let (app, state) = common::test_app_with_config_and_state(common::test_config()).await;
    let authority = human_cookie(&app).await;
    let mut alternate = get_req("/api/v1/graph", &authority);
    alternate
        .headers_mut()
        .insert("host", "other.example".parse().unwrap());
    alternate
        .headers_mut()
        .insert("origin", "http://other.example".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(alternate).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let mut rotated = (*state.config).clone();
    rotated.selfhost.operator_token =
        Some("rotated_token_0000000000000000000000000000000000".into());
    let mut state = state;
    state.config = std::sync::Arc::new(rotated);
    assert_eq!(
        saturn::api::router(state)
            .oneshot(get_req("/api/v1/graph", &authority))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn expired_and_forged_operator_cookies_are_not_authority() {
    let (app, _) = test_app().await;
    let identity = login_only(&app).await;
    for operator in ["saturn_operator=forged".to_string(), {
        let mut jar = cookie::CookieJar::new();
        jar.signed_mut(&common::test_session_key())
            .add(cookie::Cookie::new(
                "saturn_operator",
                serde_json::json!({
                    "origin": "http://localhost", "expires": 0, "token_hash": "irrelevant"
                })
                .to_string(),
            ));
        format!(
            "saturn_operator={}",
            jar.get("saturn_operator").unwrap().value()
        )
    }] {
        assert_eq!(
            app.clone()
                .oneshot(get_req("/api/v1/graph", &format!("{identity}; {operator}")))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn unproved_forwarding_headers_cannot_change_the_management_origin() {
    let (app, _) = test_app().await;
    for header in ["x-forwarded-proto", "x-saturn-external-proto"] {
        let mut request = json_req(
            Method::POST,
            "/api/v1/operator/session",
            "",
            &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }),
        );
        request
            .headers_mut()
            .insert("origin", "https://localhost".parse().unwrap());
        request
            .headers_mut()
            .insert(header, "https".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{header}");
        assert!(response.headers().get("set-cookie").is_none());
    }
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn proven_server_https_policy_sets_secure_without_authorizing_anonymous_identity() {
    const PROOF: &str = "operator_https_edge_proof_000000000000";
    let mut config = common::test_config();
    config.tenant.edge_proof = Some(PROOF.into());
    let (app, _) = common::test_app_with_config(config).await;
    let mut request = json_req(
        Method::POST,
        "/api/v1/operator/session",
        "",
        &serde_json::json!({ "token": TEST_OPERATOR_TOKEN }),
    );
    for (header, value) in [
        ("origin", "https://localhost"),
        ("x-saturn-external-proto", "https"),
        ("x-saturn-edge-proof", PROOF),
        ("x-forwarded-proto", "http"),
    ] {
        request.headers_mut().insert(header, value.parse().unwrap());
    }
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("Secure"));
    let mut request = get_req("/api/v1/graph", &cookie(&response));
    for (header, value) in [
        ("origin", "https://localhost"),
        ("x-saturn-external-proto", "https"),
        ("x-saturn-edge-proof", PROOF),
    ] {
        request.headers_mut().insert(header, value.parse().unwrap());
    }
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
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
        assert_eq!(
            app.clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "{values:?}"
        );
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
        assert_eq!(
            app.clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "{hosts:?}"
        );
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
    let mut request = get_req("/api/v1/graph", identity);
    request.headers_mut().insert(
        "x-saturn-edge-proof",
        "edge_proof_00000000000000000000000000".parse().unwrap(),
    );
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        app.oneshot(get_req("/api/v1/graph", identity))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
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
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers().get("set-cookie").is_none());
}

#[tokio::test]
async fn tailnet_proof_is_scoped_to_managed_open_auth_and_keeps_origin_and_identity_gates() {
    use common::{test_app_with_config, test_config};
    use sha2::{Digest, Sha256};
    let proof = hex::encode(Sha256::digest(format!(
        "saturn-tailnet-ingress\0{TEST_OPERATOR_TOKEN}"
    )));
    for managed in [false, true] {
        let mut config = test_config();
        config.selfhost.managed_vm = managed;
        config.api.external_base_url = Some("https://tailnet.test".into());
        let (app, _) = test_app_with_config(config).await;
        let mut login = json_req(
            Method::POST,
            "/api/v1/login",
            "",
            &serde_json::json!({"display_name":"Alice"}),
        );
        login
            .headers_mut()
            .insert("host", "tailnet.test".parse().unwrap());
        login
            .headers_mut()
            .insert("origin", "https://tailnet.test".parse().unwrap());
        let login = app.clone().oneshot(login).await.unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let identity = cookie(&login);
        for (authority, origin, expected) in [
            (
                identity.as_str(),
                "https://tailnet.test",
                if managed && !cfg!(feature = "hosted") {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                },
            ),
            ("", "https://tailnet.test", StatusCode::UNAUTHORIZED),
            (
                identity.as_str(),
                "https://evil.example",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let mut request = req(Method::GET, "/api/v1/graph", authority);
            request
                .headers_mut()
                .insert("host", "tailnet.test".parse().unwrap());
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
            request
                .headers_mut()
                .insert("x-saturn-tailnet-proof", proof.parse().unwrap());
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{managed} {origin}");
        }
        let mut duplicate = req(Method::GET, "/api/v1/graph", &identity);
        duplicate
            .headers_mut()
            .insert("host", "tailnet.test".parse().unwrap());
        duplicate
            .headers_mut()
            .insert("origin", "https://tailnet.test".parse().unwrap());
        duplicate
            .headers_mut()
            .append("x-saturn-tailnet-proof", proof.parse().unwrap());
        duplicate
            .headers_mut()
            .append("x-saturn-tailnet-proof", proof.parse().unwrap());
        assert_eq!(
            app.clone().oneshot(duplicate).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[cfg(not(feature = "hosted"))]
mod local_canvas {
    use super::*;
    use common::{test_app_on_user_store, test_config, test_session_key};
    use saturn::config::Config;
    use saturn::db;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    const HANDOFF: &str = "/api/v1/operator/canvas-session";
    const ROTATED: &str = "rotated_operator_token_for_canvas_test_0000000000";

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
            assert_eq!(root_grant.status(), StatusCode::NO_CONTENT);
            let launcher = cookie(&root_grant);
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

        async fn handoff(&self, cookies: &str, body: Value) -> Response {
            self.root
                .clone()
                .oneshot(json_req(Method::POST, HANDOFF, cookies, &body))
                .await
                .unwrap()
        }
    }

    fn identity(user: &db::User) -> String {
        format!("saturn_user={}", user.id)
    }

    fn with_grant(user: &db::User, grant: &str) -> String {
        format!("{}; {grant}", identity(user))
    }

    async fn me(app: &Router, prefix: &str, cookies: &str) -> Response {
        app.clone()
            .oneshot(get_req(&format!("{prefix}/api/v1/me"), cookies))
            .await
            .unwrap()
    }

    async fn expect_no_grant(resp: Response, status: StatusCode, code: &str) {
        assert_eq!(resp.status(), status);
        assert!(resp.headers().get("set-cookie").is_none());
        assert_eq!(body_json(resp).await["code"], code);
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
        let alice = identity(&host.alice);
        let root = host.with_launcher(&host.alice);
        let bob_root = host.with_launcher(&host.bob);
        let target = json!({"canvas_id":host.a.id});
        assert_eq!(me(&host.root, "", &root).await.status(), StatusCode::OK);
        expect_no_grant(
            me(&a, &host.a.path(), &root).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        expect_no_grant(
            host.handoff(&alice, target.clone()).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        expect_no_grant(
            host.handoff(&host.launcher, target.clone()).await,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        )
        .await;
        expect_no_grant(
            host.handoff(&bob_root, target.clone()).await,
            StatusCode::FORBIDDEN,
            "not_canvas_member",
        )
        .await;
        for missing in ["default", "not-registered", "../escape", "", "other/path"] {
            expect_no_grant(
                host.handoff(&root, json!({"canvas_id":missing})).await,
                StatusCode::NOT_FOUND,
                "unknown_canvas",
            )
            .await;
        }
        let raw = host.handoff(&root, target.clone()).await;
        assert_eq!(raw.status(), StatusCode::NO_CONTENT);
        let set_cookie = raw.headers()["set-cookie"].to_str().unwrap();
        assert!(set_cookie.starts_with("saturn_canvas_operator="));
        assert!(set_cookie.contains(&format!("Path={}/api/v1", host.a.path())));
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Lax"));
        assert!(!set_cookie.contains(TEST_OPERATOR_TOKEN));
        let authority = cookie(&raw);
        let scoped = with_grant(&host.alice, &authority);
        let resp = me(&a, &host.a.path(), &scoped).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["id"], host.alice.id);
        expect_no_grant(
            me(&host.root, "", &scoped).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        expect_no_grant(
            me(&b, &host.b.path(), &scoped).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        expect_no_grant(
            me(&a, &host.a.path(), &authority).await,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        )
        .await;
        assert_eq!(
            a.clone()
                .oneshot(json_req(
                    Method::POST,
                    &format!("{}{HANDOFF}", host.a.path()),
                    &scoped,
                    &target
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let foreign = [
            "https://elsewhere.example",
            "null",
            "https://localhost",
            "http://localhost:9001",
        ];
        for origin in foreign {
            let mut request = json_req(Method::POST, HANDOFF, &root, &target);
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
            expect_no_grant(
                host.root.clone().oneshot(request).await.unwrap(),
                StatusCode::FORBIDDEN,
                "management_origin_required",
            )
            .await;
        }
        let mut request = json_req(Method::POST, HANDOFF, &root, &target);
        request.headers_mut().remove("origin");
        expect_no_grant(
            host.root.clone().oneshot(request).await.unwrap(),
            StatusCode::FORBIDDEN,
            "management_origin_required",
        )
        .await;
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
        assert_eq!(raw.status(), StatusCode::NO_CONTENT);
        let scoped = cookie(&raw);
        let alice = with_grant(&host.alice, &scoped);
        let me_path = format!("{path}/api/v1/me");
        sqlx::query("INSERT INTO us.canvas_members(canvas_id,user_id,role,added_at) VALUES (?,?,'member',0)")
            .bind(&host.a.id).bind(&host.bob.id).execute(&host.registry).await.unwrap();
        // Both are members: a different login must still not use Alice's grant.
        expect_no_grant(
            me(&a, &path, &with_grant(&host.bob, &scoped)).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        let mut request = get_req(&me_path, &alice);
        request
            .headers_mut()
            .insert("host", "127.0.0.1".parse().unwrap());
        request
            .headers_mut()
            .insert("origin", "http://127.0.0.1".parse().unwrap());
        expect_no_grant(
            a.clone().oneshot(request).await.unwrap(),
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        let rotated = host.child(&host.a, true).await;
        expect_no_grant(
            me(&rotated, &path, &alice).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;

        let mut jar = cookie::CookieJar::new();
        jar.signed_mut(&test_session_key()).add(cookie::Cookie::new("saturn_canvas_operator",json!({
            "authority":{"origin":"http://localhost","expires":1,"token_hash":hex::encode(Sha256::digest(TEST_OPERATOR_TOKEN)),"path_prefix":path},
            "canvas_id":host.a.id,"user_id":host.alice.id,
        }).to_string()));
        let expired = format!(
            "saturn_canvas_operator={}",
            jar.get("saturn_canvas_operator").unwrap().value()
        );
        expect_no_grant(
            me(&a, &path, &with_grant(&host.alice, &expired)).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        let mut jar = cookie::CookieJar::new();
        jar.signed_mut(&test_session_key()).add(cookie::Cookie::new("saturn_canvas_operator",json!({
            "authority":{"origin":"http://localhost","expires":chrono::Utc::now().timestamp()+300,"token_hash":hex::encode(Sha256::digest(TEST_OPERATOR_TOKEN)),"path_prefix":path},
            "canvas_id":host.a.id,
        }).to_string()));
        let missing_user = format!(
            "saturn_canvas_operator={}",
            jar.get("saturn_canvas_operator").unwrap().value()
        );
        expect_no_grant(
            me(&a, &path, &with_grant(&host.alice, &missing_user)).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;

        // A stale child can still have an orphan membership row. The grant
        // must not reopen it if the registry itself no longer knows the id.
        sqlx::query("DELETE FROM us.canvases WHERE id = ?")
            .bind(&host.a.id)
            .execute(&host.registry)
            .await
            .unwrap();
        expect_no_grant(
            me(&a, &path, &alice).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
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
        expect_no_grant(
            host.handoff(&bob, body.clone()).await,
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        expect_no_grant(
            host.handoff(
                &bob_root,
                json!({"canvas_id":host.b.id,"invite":invite.token}),
            )
            .await,
            StatusCode::NOT_FOUND,
            "invalid_invite",
        )
        .await;
        assert_eq!(
            db::canvas_role(&host.registry, &host.a.id, &host.bob.id)
                .await
                .unwrap(),
            None
        );
        let granted = host.handoff(&bob_root, body.clone()).await;
        assert_eq!(granted.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            db::canvas_role(&host.registry, &host.a.id, &host.bob.id)
                .await
                .unwrap()
                .as_deref(),
            Some("member")
        );
        expect_no_grant(
            host.handoff(&bob_root, body).await,
            StatusCode::NOT_FOUND,
            "invalid_invite",
        )
        .await;
        let granted = with_grant(&host.bob, &cookie(&granted));
        assert_eq!(me(&a, &path, &granted).await.status(), StatusCode::OK);
        let proof = hex::encode(Sha256::digest(format!(
            "saturn-tailnet-ingress\0{TEST_OPERATOR_TOKEN}"
        )));
        let tailnet = |mut request: Request<Body>| {
            request
                .headers_mut()
                .insert("host", "tailnet.example".parse().unwrap());
            request
                .headers_mut()
                .insert("origin", "https://tailnet.example".parse().unwrap());
            request
                .headers_mut()
                .insert("x-saturn-tailnet-proof", proof.parse().unwrap());
            request
        };
        let request = tailnet(get_req(&format!("{path}/api/v1/me"), &bob));
        assert_eq!(
            a.clone().oneshot(request).await.unwrap().status(),
            StatusCode::OK
        );
        let request = tailnet(json_req(
            Method::POST,
            HANDOFF,
            &bob,
            &json!({"canvas_id":host.a.id}),
        ));
        expect_no_grant(
            host.root.clone().oneshot(request).await.unwrap(),
            StatusCode::FORBIDDEN,
            "human_authority_required",
        )
        .await;
        assert_eq!(
            db::remove_canvas_member(&host.registry, &host.a.id, &host.bob.id)
                .await
                .unwrap(),
            db::RemoveMember::Removed
        );
        expect_no_grant(
            me(&a, &path, &granted).await,
            StatusCode::FORBIDDEN,
            "not_canvas_member",
        )
        .await;
        expect_no_grant(
            a.oneshot(tailnet(get_req(&format!("{path}/api/v1/me"), &bob)))
                .await
                .unwrap(),
            StatusCode::FORBIDDEN,
            "not_canvas_member",
        )
        .await;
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
            serde_json::json!({"display_name": "app", "existing": true}).to_string(),
        ))
        .unwrap()
}

#[tokio::test]
async fn saturn_session_cookies_are_host_only_so_app_hosts_never_receive_them() {
    let (app, _) = test_app().await;
    let response = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            "/api/v1/login",
            "",
            &serde_json::json!({ "display_name": "human", "existing": true }),
        ))
        .await
        .unwrap();
    let identity = response.headers()["set-cookie"].to_str().unwrap();
    let operator = exchange(&app, &cookie(&response), TEST_OPERATOR_TOKEN).await;
    let operator = operator.headers()["set-cookie"].to_str().unwrap();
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
            let response = app
                .clone()
                .oneshot(browser_req(
                    method,
                    path,
                    "localhost:8080",
                    &authority,
                    origin,
                    site,
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path} {site:?}");
            assert_eq!(
                body_json(response).await["code"],
                "management_origin_required"
            );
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
            let response = app
                .clone()
                .oneshot(browser_req(
                    method,
                    path,
                    host,
                    &authority,
                    Some(&format!("http://{host}")),
                    Some("same-origin"),
                ))
                .await
                .unwrap();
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
            assert!(serde_json::from_slice::<serde_json::Value>(&body).is_err());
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
    let ok = app
        .clone()
        .oneshot(get_req("/api/v1/me", &authority))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let planted = format!("saturn_user=planted; {authority}");
    let response = app
        .clone()
        .oneshot(get_req("/api/v1/me", &planted))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
