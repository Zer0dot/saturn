//! Identity: a plain `saturn_user` id cookie, login by name with an explicit
//! confirm to reuse an existing one, and display-name changes.

use crate::common::{
    create_test_agent, test_app, test_app_with_config_and_state, test_config, test_pool, Api, Reply,
};
use axum::http::header::COOKIE;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::Router;
use saturn::api::auth::session_user;
use saturn::db;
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

/// Neither an unknown id nor an unrelated cookie logs in or creates a user.
#[tokio::test]
async fn only_a_known_id_cookie_authenticates() {
    let (api, pool) = Api::authed().await;
    for (cookie, status) in [
        (api.cookie.as_str(), StatusCode::OK),
        ("saturn_user=not-a-user", StatusCode::UNAUTHORIZED),
        ("", StatusCode::UNAUTHORIZED),
        ("session=abc:def", StatusCode::UNAUTHORIZED),
    ] {
        let reply = Api::new(&api.app, cookie).get("/api/v1/me").await;
        assert_eq!(reply.status, status, "{cookie:?}");
    }
    assert!(db::get_user(&pool, "not-a-user").await.unwrap().is_none());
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

/// The GitHub callbacks resolve the session themselves; without this cookie
/// App connect fails with `session_lost`.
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

/// `PUT /me/display-name` validates like `/login`, refuses names held by
/// another user or an agent, allows re-setting your own name, and needs auth.
#[tokio::test]
async fn set_display_name_validates_and_persists() {
    async fn rename(user: &Api, name: &str) -> Reply {
        let body = json!({ "display_name": name });
        user.put("/api/v1/me/display-name", body).await
    }

    let (app, pool) = test_app().await;
    Api::login(&app, "alice").await;
    create_test_agent(&pool, "Charlie", None).await;
    let user = Api::login(&app, "bob").await;

    let oversize = "a".repeat(65);
    let invalid = (StatusCode::BAD_REQUEST, "invalid_display_name");
    let collision = (StatusCode::CONFLICT, "name_collision");
    for (name, (status, code)) in [
        ("   ", invalid),
        (oversize.as_str(), invalid),
        ("System", invalid),
        ("alice", collision),
        ("Charlie", collision),
    ] {
        let reply = rename(&user, name).await;
        assert_eq!(reply.status, status, "{name:?}: {}", reply.text);
        assert_eq!(reply.body["code"], code, "{name:?}");
    }

    for _ in 0..2 {
        let body = rename(&user, "dana").await.ok();
        assert_eq!(body["display_name"], "dana");
    }
    let me = user.get("/api/v1/me").await.ok();
    assert_eq!(me["display_name"], "dana");

    let anonymous = rename(&Api::anon(&app), "dana").await;
    anonymous.is(StatusCode::UNAUTHORIZED);
}

/// The rename handler maps a raced UNIQUE violation to 409 by matching
/// `users.display_name` in the message; without it the race is a 500.
#[tokio::test]
async fn set_display_name_translates_unique_race_to_409() {
    let pool = test_pool().await;
    db::create_user(&pool, "alice").await.unwrap();
    let bob = db::create_user(&pool, "bob").await.unwrap();
    let err = db::set_user_display_name(&pool, &bob.id, "alice")
        .await
        .expect_err("must hit UNIQUE constraint");
    let sqlx::Error::Database(db_err) = err else {
        panic!("expected sqlx::Error::Database, got: {err:?}");
    };
    let message = db_err.message();
    assert!(message.contains("users.display_name"), "{message}");
}
