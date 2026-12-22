//! Open-auth (selfhost) identity: a plain `saturn_user` id cookie, login by
//! name with an explicit confirm to reuse an existing one.

use crate::common::{
    create_test_agent, test_app, test_app_with_config_and_state, test_config, Api, Reply,
};
use axum::http::header::COOKIE;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::Router;
use saturn::api::auth::session_user;
use serde_json::{json, Value};

async fn login(app: &Router, body: Value) -> Reply {
    Api::anon(app).post("/api/v1/login", body).await
}

/// The created or reused user's id.
async fn login_id(app: &Router, body: Value) -> String {
    let body = login(app, body).await.ok();
    body["id"].as_str().unwrap().to_string()
}

/// A refused login sets no cookie.
#[track_caller]
fn refused(reply: Reply, code: &str) -> Value {
    assert!(reply.headers.get("set-cookie").is_none(), "{}", reply.text);
    reply.code(StatusCode::CONFLICT, code)
}

/// No `Secure`/`__Host-`: the cookie must survive plain-HTTP VPN/LAN origins.
#[tokio::test]
async fn login_sets_a_plain_id_cookie_without_secure() {
    let (app, _pool) = test_app().await;
    let reply = login(&app, json!({"display_name": "alice"})).await;
    let cookie = reply.header("set-cookie").to_string();
    let body = reply.ok();
    let id = body["id"].as_str().unwrap();
    assert_eq!(body["display_name"], "alice");
    assert!(
        cookie.starts_with(&format!("saturn_user={id};")),
        "{cookie}"
    );
    for part in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=34560000"] {
        assert!(cookie.contains(part), "{part}: {cookie}");
    }
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert!(!cookie.contains("__Host-"), "{cookie}");
}

#[tokio::test]
async fn existing_name_is_409_until_confirmed_with_existing_flag() {
    let (app, _pool) = test_app().await;
    let first_id = login_id(&app, json!({"display_name": "bob"})).await;
    refused(
        login(&app, json!({"display_name": "bob"})).await,
        "name_exists",
    );

    let confirmed = login(&app, json!({"display_name": "bob", "existing": true})).await;
    let cookie = confirmed.header("set-cookie").to_string();
    assert_eq!(confirmed.ok()["id"], first_id);
    assert!(cookie.starts_with(&format!("saturn_user={first_id};")));
}

#[tokio::test]
async fn case_variant_login_offers_the_stored_name_without_aliasing() {
    let (app, _pool) = test_app().await;
    let first_id = login_id(&app, json!({"display_name": "Zer0dot"})).await;
    for existing in [false, true] {
        let body = json!({"display_name": "zer0dot", "existing": existing});
        let offered = refused(login(&app, body).await, "name_exists");
        assert_eq!(offered["name"], "Zer0dot", "existing: {existing}");
    }
    let confirmed = json!({"display_name": "Zer0dot", "existing": true});
    assert_eq!(login_id(&app, confirmed).await, first_id);
}

#[tokio::test]
async fn existing_flag_on_a_free_name_just_creates_it() {
    let (app, _pool) = test_app().await;
    let body = json!({"display_name": "carol", "existing": true});
    assert_eq!(login(&app, body).await.ok()["display_name"], "carol");
}

#[tokio::test]
async fn confirmed_login_updates_timezone() {
    let (app, _pool) = test_app().await;
    login(&app, json!({"display_name": "dan"})).await;
    let body = json!({"display_name": "dan", "existing": true, "timezone": "Europe/Berlin"});
    assert_eq!(login(&app, body).await.ok()["timezone"], "Europe/Berlin");
}

#[tokio::test]
async fn login_rejects_agent_title_collision_and_reserved_name() {
    let (app, pool) = test_app().await;
    create_test_agent(&pool, "scout", None).await;
    let reply = login(&app, json!({"display_name": "scout"})).await;
    reply.code(StatusCode::CONFLICT, "name_collision");
    let reply = login(&app, json!({"display_name": "System", "existing": true})).await;
    reply.code(StatusCode::BAD_REQUEST, "invalid_display_name");
}

/// An upgraded install still carries the hosted cookie; it must not log in.
#[tokio::test]
async fn only_a_known_id_cookie_authenticates() {
    let (api, _pool) = Api::authed().await;
    for (cookie, status) in [
        (api.cookie.as_str(), StatusCode::OK),
        ("saturn_user=not-a-user", StatusCode::UNAUTHORIZED),
        ("", StatusCode::UNAUTHORIZED),
        ("__Host-saturn_session=abc:def", StatusCode::UNAUTHORIZED),
    ] {
        let reply = Api::new(&api.app, cookie).get("/api/v1/me").await;
        assert_eq!(reply.status, status, "{cookie:?}");
    }
}

#[tokio::test]
async fn logout_clears_the_id_cookie() {
    let (api, _pool) = Api::authed().await;
    let reply = api.call(Method::POST, "/api/v1/logout", None).await;
    let removal = reply.header("set-cookie").to_string();
    reply.ok();
    assert!(removal.starts_with("saturn_user=;"), "{removal}");
    assert!(removal.contains("Max-Age=0"), "{removal}");
}

/// The GitHub callbacks resolve the session themselves; the open cookie must
/// reach them or App connect dies with `session_lost` in selfhost.
#[tokio::test]
async fn session_user_resolves_the_plain_cookie_for_public_callbacks() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let cookie = Api::login(&app, "gh-user").await.cookie;
    for (cookie, user) in [
        (Some(cookie.as_str()), Some("gh-user")),
        (None, None),
        (Some("saturn_user=nope"), None),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(cookie) = cookie {
            headers.insert(COOKIE, cookie.parse().unwrap());
        }
        let resolved = session_user(&state, &headers).await.unwrap();
        let name = resolved.map(|user| user.display_name);
        assert_eq!(name.as_deref(), user, "{cookie:?}");
    }
}

/// The seeded `system` sentinel owns BYOK keys and is hidden from `/users`;
/// a forged cookie naming it must not authenticate, on any route.
#[tokio::test]
async fn forged_system_cookie_is_forbidden() {
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    for id in ["system", "System"] {
        let forged = Api::new(&app, &format!("saturn_user={id}"));
        let reply = forged.get("/api/v1/me").await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{id}");
        assert_eq!(reply.body["code"], "forbidden", "{id}");
    }
    // The `system` row is seeded, so only the guard keeps this `None`.
    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, "saturn_user=system".parse().unwrap());
    assert!(session_user(&state, &headers).await.unwrap().is_none());
}
