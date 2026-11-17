//! Membership of a members-only canvas: who gets in, how, and who decides.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use saturn::api::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

/// A host with the open default canvas and two members-only canvases Ada
/// created, each served by its own runtime over one user store.
struct Host {
    _dir: tempfile::TempDir,
    home: Router,
    team: (Router, AppState),
    other: (Router, AppState),
    ada: String,
    bob: String,
}

async fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("user.db");
    let config = crate::common::test_config();
    let on = |id: String| {
        let (config, dir, store) = (config.clone(), dir.path().to_path_buf(), store.clone());
        async move { crate::common::test_app_on_user_store(config, &dir, &store, &id).await }
    };
    let home = on("default".to_string()).await.0;
    let ada = crate::common::make_test_cookie(&home, "ada").await.unwrap();
    let bob = crate::common::make_test_cookie(&home, "bob").await.unwrap();
    let mut ids = Vec::new();
    for name in ["Team", "Other"] {
        let (status, created) = send(
            &home,
            Method::POST,
            "/api/v1/canvases",
            &ada,
            Some(json!({ "name": name })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    let team = on(ids[0].clone()).await;
    let other = on(ids[1].clone()).await;
    Host {
        _dir: dir,
        home,
        team,
        other,
        ada,
        bob,
    }
}

/// Status and JSON body (`Null` when the body is not JSON, e.g. a stream).
async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = match body {
        Some(body) => crate::common::json_req(method, uri, cookie, &body),
        None => crate::common::req(method, uri, cookie),
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    if status == StatusCode::OK && uri.ends_with("/events") {
        return (status, Value::Null);
    }
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &Router, uri: &str, cookie: &str) -> (StatusCode, Value) {
    send(app, Method::GET, uri, cookie, None).await
}

async fn invite(app: &Router, cookie: &str) -> Value {
    let (status, body) = send(app, Method::POST, "/api/v1/canvas/invites", cookie, None).await;
    assert_eq!(status, StatusCode::CREATED);
    body
}

async fn accept(app: &Router, cookie: &str, token: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::POST,
        "/api/v1/canvas/invites/accept",
        cookie,
        Some(json!({ "token": token })),
    )
    .await
}

fn refused(response: &(StatusCode, Value)) -> bool {
    response.0 == StatusCode::FORBIDDEN
        && response.1["error"] == "not_canvas_member"
        && response.1["code"] == "not_canvas_member"
}

#[tokio::test]
async fn a_members_only_canvas_refuses_non_members_on_every_route_and_the_event_stream() {
    let host = host().await;
    let team = &host.team.0;

    for uri in [
        "/api/v1/me",
        "/api/v1/users",
        "/api/v1/agents",
        "/api/v1/graph",
        "/api/v1/events",
        "/api/v1/settings/system-prompt",
        "/api/v1/provider-keys",
        "/api/v1/skills",
        "/api/v1/integrations",
        "/api/v1/canvases",
        "/api/v1/canvas/members",
    ] {
        assert!(refused(&get(team, uri, &host.bob).await), "{uri}");
        assert_ne!(get(team, uri, &host.ada).await.0, StatusCode::FORBIDDEN);
    }
    for (uri, body) in [
        ("/api/v1/canvas/invites", None),
        ("/api/v1/canvases", Some(json!({ "name": "Mine" }))),
        ("/api/v1/logout", None),
    ] {
        let response = send(team, Method::POST, uri, &host.bob, body).await;
        assert!(refused(&response), "{uri}");
    }
    assert_eq!(get(team, "/api/v1/me", &host.ada).await.0, StatusCode::OK);
    assert_eq!(
        get(team, "/api/v1/events", &host.ada).await.0,
        StatusCode::OK
    );

    // Being refused there costs nothing elsewhere: the default canvas stays
    // open, and the registry lists only what the caller may enter.
    assert_eq!(
        get(&host.home, "/api/v1/me", &host.bob).await.0,
        StatusCode::OK
    );
    let (_, canvases) = get(&host.home, "/api/v1/canvases", &host.bob).await;
    assert_eq!(canvases.as_array().unwrap().len(), 1);
    assert_eq!(canvases[0]["id"], "default");

    // No login at all is still "log in", not "not a member".
    assert_eq!(
        get(team, "/api/v1/me", "").await.0,
        StatusCode::UNAUTHORIZED
    );
    // Logging in and the operator session work on a canvas the user is not
    // in; the session they yield is then refused like any other.
    let cy = crate::common::make_test_cookie(team, "cy").await.unwrap();
    assert!(refused(&get(team, "/api/v1/me", &cy).await));
}

#[tokio::test]
async fn an_invite_admits_one_user_once() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let cy = crate::common::make_test_cookie(&host.home, "cy")
        .await
        .unwrap();

    let before = chrono::Utc::now().timestamp();
    let issued = invite(team, &host.ada).await;
    let token = issued["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(issued["path"], format!("/#/invite/{token}"));
    let expires_at = issued["expires_at"].as_i64().unwrap();
    assert!((before..=before + 5).contains(&(expires_at - saturn::db::INVITE_TTL_SECS)));
    // Only the hash is kept.
    let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM us.canvas_invites")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(stored, vec![saturn::db::invite_token_hash(&token)]);
    assert_eq!(issued["token_hash"], stored[0].as_str());

    // Accepting needs a login, and nothing else.
    assert_eq!(accept(team, "", &token).await.0, StatusCode::UNAUTHORIZED);
    assert!(refused(&get(team, "/api/v1/me", &host.bob).await));
    assert_eq!(accept(team, &host.bob, &token).await.0, StatusCode::OK);
    assert_eq!(get(team, "/api/v1/me", &host.bob).await.0, StatusCode::OK);
    assert_eq!(
        get(team, "/api/v1/agents", &host.bob).await.0,
        StatusCode::OK
    );
    let (_, canvases) = get(&host.home, "/api/v1/canvases", &host.bob).await;
    assert_eq!(canvases[1]["role"], "member");
    // Membership is per canvas.
    assert!(refused(&get(&host.other.0, "/api/v1/me", &host.bob).await));

    let invalid = |response: (StatusCode, Value)| {
        response.0 == StatusCode::NOT_FOUND && response.1["code"] == "invalid_invite"
    };
    // Spent.
    assert!(invalid(accept(team, &cy, &token).await));
    // Never issued.
    assert!(invalid(accept(team, &cy, "nope").await));
    assert!(invalid(accept(team, &cy, &"a".repeat(2000)).await));
    // Expired.
    let expired = invite(team, &host.bob).await;
    sqlx::query("UPDATE us.canvas_invites SET expires_at = ? WHERE token_hash = ?")
        .bind(chrono::Utc::now().timestamp() - 1)
        .bind(expired["token_hash"].as_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
    assert!(invalid(
        accept(team, &cy, expired["token"].as_str().unwrap()).await
    ));
    // Revoked.
    let revoked = invite(team, &host.ada).await;
    let revoke = format!(
        "/api/v1/canvas/invites/{}",
        revoked["token_hash"].as_str().unwrap()
    );
    let (status, _) = send(team, Method::DELETE, &revoke, &host.ada, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(invalid(
        accept(team, &cy, revoked["token"].as_str().unwrap()).await
    ));
    // Issued for another canvas: refused here, still good there.
    let elsewhere = invite(&host.other.0, &host.ada).await;
    let elsewhere = elsewhere["token"].as_str().unwrap();
    assert!(invalid(accept(team, &cy, elsewhere).await));
    assert!(refused(&get(team, "/api/v1/me", &cy).await));
    assert_eq!(
        accept(&host.other.0, &cy, elsewhere).await.0,
        StatusCode::OK
    );
    assert!(refused(&get(team, "/api/v1/me", &cy).await));
}

#[tokio::test]
async fn only_an_owner_removes_members_and_a_canvas_keeps_its_last_owner() {
    let host = host().await;
    let team = &host.team.0;
    let token = invite(team, &host.ada).await["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(accept(team, &host.bob, &token).await.0, StatusCode::OK);

    let (_, members) = get(team, "/api/v1/canvas/members", &host.bob).await;
    let seen: Vec<(&str, &str)> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["display_name"].as_str().unwrap(),
                m["role"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(seen, [("ada", "owner"), ("bob", "member")]);
    let id_of = |name: &str| {
        members
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["display_name"] == name)
            .unwrap()["user_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let member = &|id: &str| format!("/api/v1/canvas/members/{id}");

    // A member may invite, but neither remove anyone nor revoke an invite.
    let pending = invite(team, &host.bob).await;
    let revoke = format!(
        "/api/v1/canvas/invites/{}",
        pending["token_hash"].as_str().unwrap()
    );
    for uri in [&member(&id_of("ada")), &member(&id_of("bob")), &revoke] {
        let (status, body) = send(team, Method::DELETE, uri, &host.bob, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "not_canvas_owner");
    }

    let ada = host.ada.as_str();
    let remove =
        |id: String| async move { send(team, Method::DELETE, &member(&id), ada, None).await };
    let (status, body) = remove(id_of("ada")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "last_owner");
    assert_eq!(remove("nobody".to_string()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(remove(id_of("bob")).await.0, StatusCode::NO_CONTENT);
    assert!(refused(&get(team, "/api/v1/me", &host.bob).await));
    assert_eq!(get(team, "/api/v1/me", &host.ada).await.0, StatusCode::OK);

    // The invite bob issued before his removal admits nobody, him included.
    let cy = crate::common::make_test_cookie(&host.home, "cy")
        .await
        .unwrap();
    let stale = pending["token"].as_str().unwrap();
    let pool = &host.team.1.pool;
    for pass in 0..2 {
        for cookie in [host.bob.as_str(), cy.as_str()] {
            let (status, body) = accept(team, cookie, stale).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "pass {pass}");
            assert_eq!(body["code"], "invalid_invite");
        }
        // Nor would it if it had escaped revocation: its issuer is gone.
        let unrevoked =
            sqlx::query("UPDATE us.canvas_invites SET revoked_at = NULL WHERE token_hash = ?")
                .bind(pending["token_hash"].as_str().unwrap())
                .execute(pool)
                .await
                .unwrap();
        assert_eq!(unrevoked.rows_affected(), 1);
    }
    let members: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM us.canvas_members WHERE role = 'member'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(members, 0);
}

#[tokio::test]
async fn an_invite_accepted_twice_at_once_admits_one_user() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let cy = crate::common::make_test_cookie(&host.home, "cy")
        .await
        .unwrap();
    for _ in 0..8 {
        let token = invite(team, &host.ada).await["token"]
            .as_str()
            .unwrap()
            .to_string();
        let (a, b) = tokio::join!(accept(team, &host.bob, &token), accept(team, &cy, &token));
        let mut statuses = [a.0, b.0];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::NOT_FOUND]);
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM us.canvas_members WHERE role = 'member'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(members, 1);
        sqlx::query("DELETE FROM us.canvas_members WHERE role = 'member'")
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn the_user_list_of_a_members_only_canvas_is_its_members() {
    let host = host().await;
    let names = |users: Value| -> Vec<String> {
        users
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["display_name"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, users) = get(&host.team.0, "/api/v1/users", &host.ada).await;
    assert_eq!(names(users), ["ada"]);
    let (_, users) = get(&host.home, "/api/v1/users", &host.bob).await;
    assert_eq!(names(users), ["ada", "bob"]);
}

#[tokio::test]
async fn a_canvas_outside_the_registry_enforces_no_membership() {
    // Sharing a store with registered canvases, but not registered itself.
    let host = host().await;
    let dir = host._dir.path();
    let (stray, _) = crate::common::test_app_on_user_store(
        crate::common::test_config(),
        dir,
        &dir.join("user.db"),
        "stray",
    )
    .await;
    assert_eq!(get(&stray, "/api/v1/me", &host.bob).await.0, StatusCode::OK);
    let (_, users) = get(&stray, "/api/v1/users", &host.bob).await;
    assert_eq!(users.as_array().unwrap().len(), 2);

    // No user store at all: nothing to be a member of.
    let (alone, _) = crate::common::test_app().await;
    let cookie = crate::common::make_test_cookie(&alone, "ada")
        .await
        .unwrap();
    assert_eq!(get(&alone, "/api/v1/me", &cookie).await.0, StatusCode::OK);
    assert_eq!(
        get(&alone, "/api/v1/canvas/members", &cookie).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        accept(&alone, &cookie, "nope").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_webhook_url_only_delivers_on_its_own_canvas() {
    let host = host().await;
    let pool = &host.team.1.pool;
    let agent = crate::common::create_test_agent(pool, "target", None).await;
    let token = "hook_token_of_team";
    let config = json!({ "kind": "webhook", "url": format!("/webhooks/{token}") }).to_string();
    let hook = saturn::db::create_integration(
        pool,
        "webhook",
        "webhook",
        "hook",
        &config,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    saturn::db::set_webhook_token(pool, &hook.id, token)
        .await
        .unwrap();
    saturn::db::create_agent_integration(pool, &agent.id, &hook.id)
        .await
        .unwrap();

    let post = |app: &Router| {
        app.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{token}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
    };
    let delivered = || async {
        saturn::db::get_agent_inbox(pool, &agent.id, true)
            .await
            .unwrap()
            .len()
    };
    // Another canvas answers exactly as it does for an unknown token.
    for app in [&host.other.0, &host.home] {
        assert_eq!(post(app).await.unwrap().status(), StatusCode::ACCEPTED);
        assert_eq!(delivered().await, 0);
    }
    assert_eq!(
        post(&host.team.0).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(delivered().await, 1);
}

/// What the supervisor asks before it lets a browser's WebSocket through:
/// the handshake carries the login but never the operator grant.
#[tokio::test]
async fn the_access_check_answers_for_a_websocket_handshake() {
    let host = host().await;
    let login = |cookie: &str| cookie.split("; ").next().unwrap().to_string();
    let check = |app: &Router, cookie: String, origin: &'static str| {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/canvas/access")
            .header("Host", "localhost")
            .header("Origin", origin)
            .header("Sec-Fetch-Mode", "websocket")
            .header("Sec-Fetch-Site", "same-origin");
        if !cookie.is_empty() {
            request = request.header("Cookie", cookie);
        }
        let app = app.clone();
        async move {
            app.oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    let own = crate::common::TEST_ORIGIN;
    let team = &host.team.0;

    // The grant-less login is not enough for the API itself.
    assert_eq!(
        get(team, "/api/v1/me", &login(&host.ada)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        check(team, login(&host.ada), own).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        check(team, login(&host.bob), own).await,
        StatusCode::FORBIDDEN
    );
    // Belonging to another canvas on the host earns nothing here.
    let elsewhere = invite(&host.other.0, &host.ada).await;
    let elsewhere = elsewhere["token"].as_str().unwrap();
    assert_eq!(
        accept(&host.other.0, &host.bob, elsewhere).await.0,
        StatusCode::OK
    );
    assert_eq!(
        check(&host.other.0, login(&host.bob), own).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        check(team, login(&host.bob), own).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        check(team, String::new(), own).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        check(team, login(&host.ada), "https://elsewhere.example").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        check(&host.home, login(&host.bob), own).await,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn members_are_listed_owners_first_then_in_joining_order() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let mut joined = vec![("bob".to_string(), host.bob.clone())];
    for name in ["zed", "cy", "al"] {
        let cookie = crate::common::make_test_cookie(&host.home, name)
            .await
            .unwrap();
        joined.push((name.to_string(), cookie));
    }
    for (_, cookie) in &joined {
        let token = invite(team, &host.ada).await["token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(accept(team, cookie, &token).await.0, StatusCode::OK);
    }
    // Everyone within the same second: the order still holds.
    sqlx::query("UPDATE us.canvas_members SET added_at = 1")
        .execute(pool)
        .await
        .unwrap();
    let (_, members) = get(team, "/api/v1/canvas/members", &host.ada).await;
    let seen: Vec<&str> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["display_name"].as_str().unwrap())
        .collect();
    assert_eq!(seen, ["ada", "bob", "zed", "cy", "al"]);
}
