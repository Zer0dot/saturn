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
    run(app, request).await
}

async fn run(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let event_stream = request.uri().path().ends_with("/events");
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    if status == StatusCode::OK && event_stream {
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
async fn chat_integration_status_requires_membership_and_stays_on_its_canvas() {
    let host = host().await;
    let agent = crate::common::create_test_agent(&host.team.1.pool, "team-agent", None).await;
    let uri = format!("/api/v1/agents/{}/integration-embeds", agent.id);
    assert!(refused(&get(&host.team.0, &uri, &host.bob).await));
    assert_eq!(
        get(&host.team.0, &uri, &host.ada).await,
        (StatusCode::OK, json!([]))
    );
    assert_eq!(
        get(&host.other.0, &uri, &host.ada).await.0,
        StatusCode::NOT_FOUND
    );
}

const CANVAS_NAME: &str = "/api/v1/canvas/name";
const CANVAS_LIST: &str = "/api/v1/canvases";

async fn rename(app: &Router, cookie: &str, name: &str) -> (StatusCode, Value) {
    send(
        app,
        Method::PUT,
        CANVAS_NAME,
        cookie,
        Some(json!({"name": name})),
    )
    .await
}

#[tokio::test]
async fn only_a_child_owner_with_current_authority_can_rename_and_only_the_name_changes() {
    let host = host().await;
    let (team, state) = &host.team;
    let agent = crate::common::create_test_agent(&state.pool, "Existing agent", None).await;
    let token = invite(team, &host.ada).await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let pending = invite(team, &host.ada).await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = &state.config.paths.canvas_id;
    let (_, before) = get(team, CANVAS_LIST, &host.ada).await;
    let before = before.as_array().unwrap();
    let previous = before.iter().find(|item| item["id"] == *id).unwrap();
    assert_eq!(previous["can_rename"], true);
    assert_eq!(previous["path"], format!("/c/{id}"));
    assert!(before
        .iter()
        .filter(|item| item["id"] != *id)
        .all(|item| item["can_rename"] == false));
    assert!(refused(&rename(team, &host.bob, "Nonmember").await));
    assert_eq!(accept(team, &host.bob, &token).await.0, StatusCode::OK);
    let (_, member_list) = get(team, CANVAS_LIST, &host.bob).await;
    assert_eq!(member_list[1]["can_rename"], false);
    let (status, denied) = rename(team, &host.bob, "Member").await;
    assert_eq!(
        (status, denied["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("canvas_rename_forbidden"))
    );
    assert_eq!(
        rename(team, "", "Anonymous").await.0,
        StatusCode::UNAUTHORIZED
    );
    let identity = host.ada.split(';').next().unwrap();
    let (status, denied) = rename(team, identity, "Without authority").await;
    assert_eq!(
        (status, denied["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("human_authority_required"))
    );
    let mut request = crate::common::json_req(
        Method::PUT,
        CANVAS_NAME,
        &host.ada,
        &json!({"name": "Foreign"}),
    );
    request
        .headers_mut()
        .insert("origin", "https://foreign.test".parse().unwrap());
    let (status, denied) = run(team, request).await;
    assert_eq!(
        (status, denied["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("management_origin_required"))
    );
    for invalid in [" ", &"🪐".repeat(65)] {
        let (status, denied) = rename(team, &host.ada, invalid).await;
        assert_eq!(
            (status, denied["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_name"))
        );
    }
    assert_eq!(get(team, CANVAS_LIST, &host.ada).await.1, json!(before));

    let name = "🪐".repeat(64);
    let (status, changed) = rename(team, &host.ada, &format!("  {name}  ")).await;
    let mut expected = previous.clone();
    expected["name"] = json!(name);
    assert_eq!((status, changed), (StatusCode::OK, expected.clone()));
    let mut list = before.clone();
    *list.iter_mut().find(|item| item["id"] == *id).unwrap() = expected;
    assert_eq!(get(team, CANVAS_LIST, &host.ada).await.1, json!(list));
    assert_eq!(
        get(team, &format!("/api/v1/agents/{}", agent.id), &host.bob)
            .await
            .1["id"],
        agent.id
    );
    let cy = crate::common::make_test_cookie(&host.home, "cy")
        .await
        .unwrap();
    assert_eq!(accept(team, &cy, &pending).await.0, StatusCode::OK);
    assert!(refused(&get(&host.other.0, "/api/v1/me", &cy).await));
}

#[tokio::test]
async fn local_operator_renames_default_without_creating_a_role_or_changing_access() {
    let host = host().await;
    let (_, list) = get(&host.home, CANVAS_LIST, &host.ada).await;
    let default = &list[0];
    assert_eq!(default["id"], "default");
    assert_eq!(default["can_rename"], true);
    let identity = host.ada.split(';').next().unwrap();
    assert_eq!(
        rename(&host.home, identity, "Impostor").await.0,
        StatusCode::FORBIDDEN
    );
    let mut expected = default.clone();
    expected["name"] = json!("Our home");
    assert_eq!(
        rename(&host.home, &host.ada, " Our home ").await,
        (StatusCode::OK, expected.clone())
    );
    assert_eq!(expected["path"], "");
    assert!(expected["role"].is_null());
    let (_, bob_list) = get(&host.home, CANVAS_LIST, &host.bob).await;
    assert_eq!(bob_list, json!([expected]));
    assert_eq!(
        get(&host.home, "/api/v1/me", &host.bob).await.0,
        StatusCode::OK
    );
    assert!(refused(&get(&host.team.0, "/api/v1/me", &host.bob).await));

    let root = host._dir.path();
    let store = root.join("user.db");
    let (reopened, _) = crate::common::test_app_on_user_store(
        crate::common::test_config(),
        root,
        &store,
        "default",
    )
    .await;
    assert_eq!(
        get(&reopened, CANVAS_LIST, &host.bob).await.1,
        json!([expected])
    );
    let (unknown, _) = crate::common::test_app_on_user_store(
        crate::common::test_config(),
        root,
        &store,
        "unknown",
    )
    .await;
    assert_eq!(
        rename(&unknown, &host.ada, "Wrong runtime").await.0,
        StatusCode::FORBIDDEN
    );
    let (standalone, _) = crate::common::test_app().await;
    let cookie = crate::common::make_test_cookie(&standalone, "operator")
        .await
        .unwrap();
    assert_eq!(
        rename(&standalone, &cookie, "No registry").await.0,
        StatusCode::NOT_FOUND
    );
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn hosted_default_requires_its_explicit_tenant_owner_and_verified_edge() {
    const OWNER: &str = "google:tenant-owner";
    const PROVISIONED: &str = "github:tenant-owner";
    const PROOF: &str = "local-hosted-fixture-proof";
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("user.db");
    // Proof alone or owner alone must not silently opt into a hosted rename.
    for (owner, proof) in [
        (None, Some(PROOF)),
        (Some(OWNER), None),
        (Some(OWNER), Some(PROOF)),
    ] {
        let mut config = crate::common::test_config();
        config.tenant.owner = owner.map(str::to_owned);
        config.tenant.edge_proof = proof.map(str::to_owned);
        let (app, state) =
            crate::common::test_app_on_user_store(config, dir.path(), &store, "default").await;
        if saturn::db::get_user(&state.pool, PROVISIONED)
            .await
            .unwrap()
            .is_none()
        {
            saturn::db::create_user_with_id(&state.pool, PROVISIONED, "provisioned")
                .await
                .unwrap();
        }
        let owner_cookie = crate::common::mint_signed_session_cookie(OWNER);
        let owner_identity = owner_cookie.split(';').next().unwrap();
        let member = crate::common::mint_signed_session_cookie(PROVISIONED);
        let with_proof = |method, uri, cookie: &str| {
            let mut request = if method == Method::PUT {
                crate::common::json_req(method, uri, cookie, &json!({"name": "Tenant home"}))
            } else {
                crate::common::req(method, uri, cookie)
            };
            request.headers_mut().insert(
                "fly-replay-src",
                format!("instance=local;state={PROOF}").parse().unwrap(),
            );
            request
        };
        let current_cap = if proof.is_some() {
            owner_identity
        } else {
            owner_cookie.as_str()
        };
        let allowed = owner.is_some() && proof.is_some();
        assert_eq!(
            run(&app, with_proof(Method::GET, CANVAS_LIST, current_cap))
                .await
                .1[0]["can_rename"],
            allowed
        );
        assert_eq!(
            run(&app, with_proof(Method::GET, CANVAS_LIST, &member))
                .await
                .1[0]["can_rename"],
            false
        );
        assert_eq!(
            run(&app, with_proof(Method::PUT, CANVAS_NAME, &member))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let (status, body) = run(&app, with_proof(Method::PUT, CANVAS_NAME, current_cap)).await;
        if allowed {
            assert_eq!((status, body["path"].as_str()), (StatusCode::OK, Some("")));
            assert_eq!(body["id"], "default");
            assert_eq!(body["name"], "Tenant home");
            let (status, denied) = rename(&app, &owner_cookie, "Without edge").await;
            assert_eq!(
                (status, denied["code"].as_str()),
                (StatusCode::FORBIDDEN, Some("edge_proof_required"))
            );
        } else {
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::FORBIDDEN, Some("canvas_rename_forbidden"))
            );
        }
    }
}

#[tokio::test]
async fn retiring_a_child_requires_its_owner_and_keeps_all_other_canvases_open_as_before() {
    use saturn::db;
    let host = host().await;
    let (team, state) = (&host.team.0, &host.team.1);
    let child = &state.config.paths.canvas_id;
    let pool = &state.pool;
    let token = invite(team, &host.ada).await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(accept(team, &host.bob, &token).await.0, StatusCode::OK);
    let pending = invite(team, &host.ada).await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let cy = crate::common::make_test_cookie(&host.home, "cy")
        .await
        .unwrap();
    let other = crate::common::create_test_agent(&host.other.1.pool, "Sibling data", None).await;
    let kept = crate::common::create_test_agent(pool, "Recovery data", None).await;
    let delete = |app, cookie| send(app, Method::DELETE, "/api/v1/canvas", cookie, None);

    let (_, list) = get(team, CANVAS_LIST, &host.ada).await;
    assert_eq!(list[1]["id"], *child);
    assert_eq!(list[1]["can_delete"], true);
    assert_eq!(list[0]["can_delete"], false);
    assert_eq!(list[2]["can_delete"], false);
    assert_eq!(
        get(team, CANVAS_LIST, &host.bob).await.1[1]["can_delete"],
        false
    );
    assert_eq!(
        delete(&host.home, &host.ada).await.1["code"],
        "canvas_delete_forbidden"
    );
    assert_eq!(
        delete(team, &host.bob).await.1["code"],
        "canvas_delete_forbidden"
    );
    assert!(refused(&delete(team, &cy).await));
    assert_eq!(delete(team, "").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        delete(team, host.ada.split(';').next().unwrap()).await.1["code"],
        "human_authority_required"
    );
    let mut request = crate::common::req(Method::DELETE, "/api/v1/canvas", &host.ada);
    request
        .headers_mut()
        .insert("origin", "https://foreign.test".parse().unwrap());
    assert_eq!(
        run(team, request).await.1["code"],
        "management_origin_required"
    );
    assert!(!db::canvas_retired(pool, child).await.unwrap());

    // A concurrent invite either completes before the retirement or does not
    // complete; in both orderings nobody can keep or regain admission.
    let (retired, racing_invite) =
        tokio::join!(delete(team, &host.ada), accept(team, &cy, &pending));
    assert_eq!(
        retired,
        (StatusCode::ACCEPTED, json!({"status": "retiring"}))
    );
    assert!(matches!(
        racing_invite.0,
        StatusCode::OK | StatusCode::NOT_FOUND
    ));
    assert!(db::canvas_retired(pool, child).await.unwrap());
    assert!(!db::canvas_registered(pool, child).await.unwrap());
    assert!(!db::canvas_is_open(pool, child).await.unwrap());
    assert!(db::list_canvas_members(pool, child)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        accept(team, &cy, &pending).await.1["code"],
        "invalid_invite"
    );
    assert!(refused(
        &get(team, "/api/v1/canvas/access", &host.ada).await
    ));
    assert!(refused(&get(team, "/api/v1/events", &host.bob).await));
    assert!(refused(&delete(team, &host.ada).await));
    assert!(db::get_agent(pool, &kept.id).await.unwrap().is_some());
    assert_eq!(
        get(&host.home, "/api/v1/me", &host.bob).await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(
            &host.other.0,
            &format!("/api/v1/agents/{}", other.id),
            &host.ada
        )
        .await
        .1["id"],
        other.id
    );
    let (_, visible) = get(&host.home, CANVAS_LIST, &host.ada).await;
    assert_eq!(visible.as_array().unwrap().len(), 2);
    assert!(visible
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["id"] != *child));

    let after = db::create_canvas(pool, "Team", "replacement-owner")
        .await
        .unwrap();
    assert_ne!(after.id, *child);
    let slot: i64 = sqlx::query_scalar("SELECT ordinal FROM us.canvases WHERE id = ?")
        .bind(&after.id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(slot, 3, "a new canvas does not reuse the retired slot");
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
    assert_eq!(
        send(
            &host.team.0,
            Method::DELETE,
            "/api/v1/canvas",
            &host.ada,
            None
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        post(&host.team.0).await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        delivered().await,
        1,
        "a webhook racing retirement must not deliver"
    );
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
