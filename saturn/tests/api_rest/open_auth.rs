//! Open-auth (selfhost) identity: a plain `saturn_user` id cookie, login by
//! name with an explicit confirm to reuse an existing one.

use crate::common::{
    body_json, create_test_agent, get_req, make_test_cookie, req, test_app, test_app_authed,
    test_app_with_config_and_state, test_config,
};
use axum::body::Body;
use axum::http::header::COOKIE;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use saturn::api::auth::{session_user, OPEN_COOKIE_NAME};
use tower::ServiceExt;

fn login_req(body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/api/v1/login")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn set_cookie(resp: &axum::response::Response) -> String {
    resp.headers()
        .get("set-cookie")
        .expect("set-cookie header")
        .to_str()
        .unwrap()
        .to_string()
}

#[test]
fn cookie_name_is_the_cross_crate_literal() {
    assert_eq!(OPEN_COOKIE_NAME, "saturn_user");
}

/// No `Secure`/`__Host-`: the cookie must survive plain-HTTP VPN/LAN origins.
#[tokio::test]
async fn login_sets_a_plain_id_cookie_without_secure() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(login_req(r#"{"display_name":"alice"}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = set_cookie(&resp);
    let body = body_json(resp).await;
    let id = body["id"].as_str().unwrap();
    assert_eq!(body["display_name"], "alice");
    assert!(
        cookie.starts_with(&format!("saturn_user={id};")),
        "{cookie}"
    );
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
    assert!(cookie.contains("Max-Age=34560000"), "{cookie}");
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert!(!cookie.contains("__Host-"), "{cookie}");
}

#[tokio::test]
async fn existing_name_is_409_until_confirmed_with_existing_flag() {
    let (app, _pool) = test_app().await;
    let first = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"bob"}"#))
        .await
        .unwrap();
    let first_id = body_json(first).await["id"].as_str().unwrap().to_string();

    let second = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"bob"}"#))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::CONFLICT);
    assert!(second.headers().get("set-cookie").is_none());
    assert_eq!(body_json(second).await["code"], "name_exists");

    let confirmed = app
        .oneshot(login_req(r#"{"display_name":"bob","existing":true}"#))
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    let cookie = set_cookie(&confirmed);
    assert_eq!(body_json(confirmed).await["id"], first_id);
    assert!(cookie.starts_with(&format!("saturn_user={first_id};")));
}

#[tokio::test]
async fn case_variant_login_offers_the_stored_name_without_aliasing() {
    let (app, _pool) = test_app().await;
    let first = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"Zer0dot"}"#))
        .await
        .unwrap();
    let first_id = body_json(first).await["id"].as_str().unwrap().to_string();

    let variant = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"zer0dot"}"#))
        .await
        .unwrap();
    assert_eq!(variant.status(), StatusCode::CONFLICT);
    assert!(variant.headers().get("set-cookie").is_none());
    let body = body_json(variant).await;
    assert_eq!(body["code"], "name_exists");
    assert_eq!(body["name"], "Zer0dot");

    let aliased = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"zer0dot","existing":true}"#))
        .await
        .unwrap();
    assert_eq!(aliased.status(), StatusCode::CONFLICT);
    assert!(aliased.headers().get("set-cookie").is_none());
    assert_eq!(body_json(aliased).await["name"], "Zer0dot");

    let confirmed = app
        .oneshot(login_req(r#"{"display_name":"Zer0dot","existing":true}"#))
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    assert_eq!(body_json(confirmed).await["id"], first_id);
}

#[tokio::test]
async fn existing_flag_on_a_free_name_just_creates_it() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(login_req(r#"{"display_name":"carol","existing":true}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["display_name"], "carol");
}

#[tokio::test]
async fn confirmed_login_updates_timezone() {
    let (app, _pool) = test_app().await;
    app.clone()
        .oneshot(login_req(r#"{"display_name":"dan"}"#))
        .await
        .unwrap();
    let resp = app
        .oneshot(login_req(
            r#"{"display_name":"dan","existing":true,"timezone":"Europe/Berlin"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["timezone"], "Europe/Berlin");
}

#[tokio::test]
async fn login_rejects_agent_title_collision_and_reserved_name() {
    let (app, pool) = test_app().await;
    create_test_agent(&pool, "scout", None).await;
    let resp = app
        .clone()
        .oneshot(login_req(r#"{"display_name":"scout"}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(resp).await["code"], "name_collision");

    let resp = app
        .oneshot(login_req(r#"{"display_name":"System","existing":true}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "invalid_display_name");
}

#[tokio::test]
async fn cookie_authenticates_and_unknown_or_missing_cookie_is_401() {
    let (app, _pool, cookie) = test_app_authed().await;
    let ok = app
        .clone()
        .oneshot(get_req("/api/v1/me", &cookie))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    let unknown = app
        .clone()
        .oneshot(get_req("/api/v1/me", "saturn_user=not-a-user"))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);

    let none = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
}

/// An upgraded install still carries the hosted cookie; it must not log in.
#[tokio::test]
async fn hosted_cookie_shape_is_ignored() {
    let (app, _pool) = test_app().await;
    let resp = app
        .oneshot(get_req("/api/v1/me", "__Host-saturn_session=abc:def"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn logout_clears_the_id_cookie() {
    let (app, _pool, cookie) = test_app_authed().await;
    let resp = app
        .oneshot(req(Method::POST, "/api/v1/logout", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let removal = set_cookie(&resp);
    assert!(removal.starts_with("saturn_user=;"), "{removal}");
    assert!(removal.contains("Max-Age=0"), "{removal}");
}

/// The GitHub callbacks resolve the session themselves; the open cookie must
/// reach them or App connect dies with `session_lost` in selfhost.
#[tokio::test]
async fn session_user_resolves_the_plain_cookie_for_public_callbacks() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let cookie = make_test_cookie(&app, "gh-user").await.unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, cookie.parse().unwrap());
    let user = session_user(&state, &headers)
        .await
        .unwrap()
        .expect("cookie resolves to its user");
    assert_eq!(user.display_name, "gh-user");

    assert!(session_user(&state, &HeaderMap::new())
        .await
        .unwrap()
        .is_none());
    let mut bogus = HeaderMap::new();
    bogus.insert(COOKIE, "saturn_user=nope".parse().unwrap());
    assert!(session_user(&state, &bogus).await.unwrap().is_none());
}

/// The seeded `system` sentinel owns BYOK keys and is hidden from `/users`;
/// a forged cookie naming it must not authenticate, on any route.
#[tokio::test]
async fn forged_system_cookie_is_forbidden() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    for id in ["system", "System"] {
        let resp = app
            .clone()
            .oneshot(get_req("/api/v1/me", &format!("saturn_user={id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{id}");
        assert_eq!(body_json(resp).await["code"], "forbidden");
    }
    // The `system` row is seeded, so only the guard keeps this `None`.
    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, "saturn_user=system".parse().unwrap());
    assert!(session_user(&state, &headers).await.unwrap().is_none());
}
