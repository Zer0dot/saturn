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
