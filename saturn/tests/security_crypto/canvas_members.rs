//! Membership of a members-only canvas: who gets in, how, and who decides.

use crate::common::{
    create_test_agent, exec, get_req, json_req, req, scalar, test_app, Api, Reply, TEST_ORIGIN,
};
use crate::support::Store;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use saturn::api::AppState;
use serde_json::{json, Value};
use tower::ServiceExt;

const CANVAS_NAME: &str = "/api/v1/canvas/name";
const CANVAS_LIST: &str = "/api/v1/canvases";
const FOREIGN_ORIGIN: &str = "https://foreign.test";
const MEMBER_COUNT: &str = "SELECT COUNT(*) FROM us.canvas_members WHERE role = 'member'";

/// A host with the open default canvas and two members-only canvases Ada
/// created, each served by its own runtime over one user store.
struct Host {
    store: Store,
    home: Router,
    team: (Router, AppState),
    other: (Router, AppState),
    ada: String,
    bob: String,
}

async fn host() -> Host {
    let store = Store::new();
    let home = store.runtime("default").await.0;
    let ada = login(&home, "ada").await;
    let bob = login(&home, "bob").await;
    let mut ids = Vec::new();
    for name in ["Team", "Other"] {
        let body = Some(json!({ "name": name }));
        let created = call(&home, Method::POST, CANVAS_LIST, &ada, body).await;
        let created = created.is(StatusCode::CREATED);
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    let team = store.runtime(&ids[0]).await;
    let other = store.runtime(&ids[1]).await;
    Host {
        store,
        home,
        team,
        other,
        ada,
        bob,
    }
}

async fn login(app: &Router, name: &str) -> String {
    Api::login(app, name).await.cookie
}

/// The login half of a cookie, without the operator grant.
fn identity(cookie: &str) -> &str {
    cookie.split(';').next().unwrap()
}

/// Sends `cookie` verbatim: an empty one is an empty `Cookie` header.
async fn call(app: &Router, method: Method, uri: &str, cookie: &str, body: Option<Value>) -> Reply {
    let request = match body {
        Some(body) => json_req(method, uri, cookie, &body),
        None => req(method, uri, cookie),
    };
    Api::anon(app).send(request).await
}

async fn get(app: &Router, uri: &str, cookie: &str) -> Reply {
    call(app, Method::GET, uri, cookie, None).await
}

/// The status alone: an admitted event stream never ends, so is not read.
async fn status(app: &Router, uri: &str, cookie: &str) -> StatusCode {
    let response = app.clone().oneshot(get_req(uri, cookie)).await.unwrap();
    response.status()
}

/// `request` as sent from a foreign browser origin.
async fn from_foreign_origin(app: &Router, mut request: Request<Body>) -> Reply {
    let origin = FOREIGN_ORIGIN.parse().unwrap();
    request.headers_mut().insert("origin", origin);
    Api::anon(app).send(request).await
}

async fn invite(app: &Router, cookie: &str) -> Value {
    let reply = call(app, Method::POST, "/api/v1/canvas/invites", cookie, None).await;
    reply.is(StatusCode::CREATED)
}

async fn invite_token(app: &Router, cookie: &str) -> String {
    invite(app, cookie).await["token"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn accept(app: &Router, cookie: &str, token: &str) -> Reply {
    let body = Some(json!({ "token": token }));
    call(
        app,
        Method::POST,
        "/api/v1/canvas/invites/accept",
        cookie,
        body,
    )
    .await
}

async fn rename(app: &Router, cookie: &str, name: &str) -> Reply {
    let body = Some(json!({"name": name}));
    call(app, Method::PUT, CANVAS_NAME, cookie, body).await
}

#[track_caller]
fn refused(reply: Reply) {
    let body = reply.code(StatusCode::FORBIDDEN, "not_canvas_member");
    assert_eq!(body["error"], "not_canvas_member");
}

/// Status first: an admitted event stream never ends, so a regression must
/// fail here rather than hang reading the body.
async fn refused_get(app: &Router, uri: &str, cookie: &str) {
    let response = app.clone().oneshot(get_req(uri, cookie)).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20);
    let body: Value = serde_json::from_slice(&bytes.await.unwrap()).unwrap();
    assert_eq!(body["code"], "not_canvas_member", "{uri}");
    assert_eq!(body["error"], "not_canvas_member", "{uri}");
}

#[track_caller]
fn invalid_invite(reply: Reply) {
    reply.code(StatusCode::NOT_FOUND, "invalid_invite");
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
        refused_get(team, uri, &host.bob).await;
        let admitted = status(team, uri, &host.ada).await;
        assert_ne!(admitted, StatusCode::FORBIDDEN, "{uri}");
    }
    for (uri, body) in [
        ("/api/v1/canvas/invites", None),
        ("/api/v1/canvases", Some(json!({ "name": "Mine" }))),
        ("/api/v1/logout", None),
    ] {
        refused(call(team, Method::POST, uri, &host.bob, body).await);
    }
    let subscriptions = "/api/v1/events/subscriptions";
    let body = json!({"connection_id": "any", "revision": 1, "agent_ids": []});
    refused(call(team, Method::PUT, subscriptions, &host.bob, Some(body)).await);
    get(team, "/api/v1/me", &host.ada).await.ok();
    assert_eq!(
        status(team, "/api/v1/events", &host.ada).await,
        StatusCode::OK
    );

    // Being refused there costs nothing elsewhere: the default canvas stays
    // open, and the registry lists only what the caller may enter.
    get(&host.home, "/api/v1/me", &host.bob).await.ok();
    let canvases = get(&host.home, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(canvases.as_array().unwrap().len(), 1);
    assert_eq!(canvases[0]["id"], "default");

    // No login at all is still "log in", not "not a member".
    let reply = get(team, "/api/v1/me", "").await;
    reply.is(StatusCode::UNAUTHORIZED);
    // Logging in and the operator session work on a canvas the user is not
    // in; the session they yield is then refused like any other.
    let cy = login(team, "cy").await;
    refused_get(team, "/api/v1/me", &cy).await;
}

#[tokio::test]
async fn chat_integration_status_requires_membership_and_stays_on_its_canvas() {
    let host = host().await;
    let agent = create_test_agent(&host.team.1.pool, "team-agent", None).await;
    let uri = format!("/api/v1/agents/{}/integration-embeds", agent.id);
    refused_get(&host.team.0, &uri, &host.bob).await;
    assert_eq!(get(&host.team.0, &uri, &host.ada).await.ok(), json!([]));
    let reply = get(&host.other.0, &uri, &host.ada).await;
    reply.is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_a_child_owner_with_current_authority_can_rename_and_only_the_name_changes() {
    let host = host().await;
    let (team, state) = &host.team;
    let agent = create_test_agent(&state.pool, "Existing agent", None).await;
    let token = invite_token(team, &host.ada).await;
    let pending = invite_token(team, &host.ada).await;
    let id = &state.config.paths.canvas_id;
    let before = get(team, CANVAS_LIST, &host.ada).await.ok();
    let before = before.as_array().unwrap();
    let previous = before.iter().find(|item| item["id"] == *id).unwrap();
    assert_eq!(previous["can_rename"], true);
    assert_eq!(previous["path"], format!("/c/{id}"));
    assert!(before
        .iter()
        .filter(|item| item["id"] != *id)
        .all(|item| item["can_rename"] == false));
    refused(rename(team, &host.bob, "Nonmember").await);
    accept(team, &host.bob, &token).await.ok();
    let member_list = get(team, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(member_list[1]["can_rename"], false);
    let reply = rename(team, &host.bob, "Member").await;
    reply.code(StatusCode::FORBIDDEN, "canvas_rename_forbidden");
    let reply = rename(team, "", "Anonymous").await;
    reply.is(StatusCode::UNAUTHORIZED);
    let reply = rename(team, identity(&host.ada), "Without authority").await;
    reply.code(StatusCode::FORBIDDEN, "human_authority_required");
    let request = json_req(
        Method::PUT,
        CANVAS_NAME,
        &host.ada,
        &json!({"name": "Foreign"}),
    );
    let reply = from_foreign_origin(team, request).await;
    reply.code(StatusCode::FORBIDDEN, "management_origin_required");
    for invalid in [" ", &"🪐".repeat(65)] {
        let reply = rename(team, &host.ada, invalid).await;
        reply.code(StatusCode::BAD_REQUEST, "invalid_name");
    }
    assert_eq!(get(team, CANVAS_LIST, &host.ada).await.ok(), json!(before));

    let name = "🪐".repeat(64);
    let changed = rename(team, &host.ada, &format!("  {name}  ")).await.ok();
    let mut expected = previous.clone();
    expected["name"] = json!(name);
    assert_eq!(changed, expected);
    let mut list = before.clone();
    *list.iter_mut().find(|item| item["id"] == *id).unwrap() = expected;
    assert_eq!(get(team, CANVAS_LIST, &host.ada).await.ok(), json!(list));
    let uri = format!("/api/v1/agents/{}", agent.id);
    assert_eq!(get(team, &uri, &host.bob).await.ok()["id"], agent.id);
    let cy = login(&host.home, "cy").await;
    accept(team, &cy, &pending).await.ok();
    refused_get(&host.other.0, "/api/v1/me", &cy).await;
}

#[tokio::test]
async fn local_operator_renames_default_without_creating_a_role_or_changing_access() {
    let host = host().await;
    let list = get(&host.home, CANVAS_LIST, &host.ada).await.ok();
    let default = &list[0];
    assert_eq!(default["id"], "default");
    assert_eq!(default["can_rename"], true);
    let reply = rename(&host.home, identity(&host.ada), "Impostor").await;
    reply.is(StatusCode::FORBIDDEN);
    let mut expected = default.clone();
    expected["name"] = json!("Our home");
    let renamed = rename(&host.home, &host.ada, " Our home ").await.ok();
    assert_eq!(renamed, expected);
    assert_eq!(expected["path"], "");
    assert!(expected["role"].is_null());
    let bob_list = get(&host.home, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(bob_list, json!([expected]));
    get(&host.home, "/api/v1/me", &host.bob).await.ok();
    refused_get(&host.team.0, "/api/v1/me", &host.bob).await;

    let (reopened, _) = host.store.runtime("default").await;
    let reopened_list = get(&reopened, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(reopened_list, json!([expected]));
    let (unknown, _) = host.store.runtime("unknown").await;
    let reply = rename(&unknown, &host.ada, "Wrong runtime").await;
    reply.is(StatusCode::FORBIDDEN);
    let (standalone, _) = test_app().await;
    let cookie = login(&standalone, "operator").await;
    let reply = rename(&standalone, &cookie, "No registry").await;
    reply.is(StatusCode::NOT_FOUND);
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn hosted_default_requires_its_explicit_tenant_owner_and_verified_edge() {
    const OWNER: &str = "google:tenant-owner";
    const PROVISIONED: &str = "github:tenant-owner";
    const PROOF: &str = "local-hosted-fixture-proof";
    let mut store = Store::new();
    // Proof alone or owner alone must not silently opt into a hosted rename.
    for (owner, proof) in [
        (None, Some(PROOF)),
        (Some(OWNER), None),
        (Some(OWNER), Some(PROOF)),
    ] {
        store.config.tenant.owner = owner.map(str::to_owned);
        store.config.tenant.edge_proof = proof.map(str::to_owned);
        let (app, state) = store.runtime("default").await;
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
        let member = crate::common::mint_signed_session_cookie(PROVISIONED);
        let api = Api::anon(&app);
        let with_proof = |method, uri, cookie: &str| {
            let mut request = if method == Method::PUT {
                json_req(method, uri, cookie, &json!({"name": "Tenant home"}))
            } else {
                req(method, uri, cookie)
            };
            request.headers_mut().insert(
                "fly-replay-src",
                format!("instance=local;state={PROOF}").parse().unwrap(),
            );
            api.send(request)
        };
        let current_cap = if proof.is_some() {
            identity(&owner_cookie)
        } else {
            owner_cookie.as_str()
        };
        let allowed = owner.is_some() && proof.is_some();
        let list = with_proof(Method::GET, CANVAS_LIST, current_cap).await;
        assert_eq!(list.body[0]["can_rename"], allowed);
        let list = with_proof(Method::GET, CANVAS_LIST, &member).await;
        assert_eq!(list.body[0]["can_rename"], false);
        let reply = with_proof(Method::PUT, CANVAS_NAME, &member).await;
        reply.is(StatusCode::FORBIDDEN);
        let reply = with_proof(Method::PUT, CANVAS_NAME, current_cap).await;
        if allowed {
            let body = reply.ok();
            assert_eq!(body["path"], "");
            assert_eq!(body["id"], "default");
            assert_eq!(body["name"], "Tenant home");
            let reply = rename(&app, &owner_cookie, "Without edge").await;
            reply.code(StatusCode::FORBIDDEN, "edge_proof_required");
        } else {
            reply.code(StatusCode::FORBIDDEN, "canvas_rename_forbidden");
        }
    }
}

#[tokio::test]
async fn retiring_a_child_requires_its_owner_and_keeps_all_other_canvases_open_as_before() {
    use saturn::db;
    let host = host().await;
    let (team, state) = &host.team;
    let child = &state.config.paths.canvas_id;
    let pool = &state.pool;
    let token = invite_token(team, &host.ada).await;
    accept(team, &host.bob, &token).await.ok();
    let pending = invite_token(team, &host.ada).await;
    let cy = login(&host.home, "cy").await;
    let other = create_test_agent(&host.other.1.pool, "Sibling data", None).await;
    let kept = create_test_agent(pool, "Recovery data", None).await;
    let delete = |app, cookie| call(app, Method::DELETE, "/api/v1/canvas", cookie, None);

    let list = get(team, CANVAS_LIST, &host.ada).await.ok();
    assert_eq!(list[1]["id"], *child);
    assert_eq!(list[1]["can_delete"], true);
    assert_eq!(list[0]["can_delete"], false);
    assert_eq!(list[2]["can_delete"], false);
    let list = get(team, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(list[1]["can_delete"], false);
    let code = |reply: Reply| reply.body["code"].clone();
    let forbidden = "canvas_delete_forbidden";
    assert_eq!(code(delete(&host.home, &host.ada).await), forbidden);
    assert_eq!(code(delete(team, &host.bob).await), forbidden);
    refused(delete(team, &cy).await);
    assert_eq!(delete(team, "").await.status, StatusCode::UNAUTHORIZED);
    let reply = delete(team, identity(&host.ada)).await;
    assert_eq!(code(reply), "human_authority_required");
    let request = req(Method::DELETE, "/api/v1/canvas", &host.ada);
    let reply = from_foreign_origin(team, request).await;
    assert_eq!(code(reply), "management_origin_required");
    assert!(!db::canvas_retired(pool, child).await.unwrap());

    // A concurrent invite either completes before the retirement or does not
    // complete; in both orderings nobody can keep or regain admission.
    let (retired, racing_invite) =
        tokio::join!(delete(team, &host.ada), accept(team, &cy, &pending));
    let retired = retired.is(StatusCode::ACCEPTED);
    assert_eq!(retired, json!({"status": "retiring"}));
    assert!(matches!(
        racing_invite.status,
        StatusCode::OK | StatusCode::NOT_FOUND
    ));
    assert!(db::canvas_retired(pool, child).await.unwrap());
    assert!(!db::canvas_registered(pool, child).await.unwrap());
    assert!(!db::canvas_is_open(pool, child).await.unwrap());
    let members = db::list_canvas_members(pool, child).await.unwrap();
    assert!(members.is_empty());
    let reply = accept(team, &cy, &pending).await;
    assert_eq!(code(reply), "invalid_invite");
    refused_get(team, "/api/v1/canvas/access", &host.ada).await;
    refused_get(team, "/api/v1/events", &host.bob).await;
    refused(delete(team, &host.ada).await);
    assert!(db::get_agent(pool, &kept.id).await.unwrap().is_some());
    get(&host.home, "/api/v1/me", &host.bob).await.ok();
    let uri = format!("/api/v1/agents/{}", other.id);
    assert_eq!(
        get(&host.other.0, &uri, &host.ada).await.body["id"],
        other.id
    );
    let visible = get(&host.home, CANVAS_LIST, &host.ada).await.body;
    let visible = visible.as_array().unwrap();
    assert_eq!(visible.len(), 2);
    assert!(visible.iter().all(|row| row["id"] != *child));

    let after = db::create_canvas(pool, "Team", "replacement-owner")
        .await
        .unwrap();
    assert_ne!(after.id, *child);
    let sql = "SELECT ordinal FROM us.canvases WHERE id = ?";
    let slot: i64 = scalar(pool, sql, &[&after.id]).await;
    assert_eq!(slot, 3, "a new canvas does not reuse the retired slot");
}

#[tokio::test]
async fn an_invite_admits_one_user_once() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let cy = login(&host.home, "cy").await;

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
    accept(team, "", &token).await.is(StatusCode::UNAUTHORIZED);
    refused_get(team, "/api/v1/me", &host.bob).await;
    accept(team, &host.bob, &token).await.ok();
    get(team, "/api/v1/me", &host.bob).await.ok();
    get(team, "/api/v1/agents", &host.bob).await.ok();
    let canvases = get(&host.home, CANVAS_LIST, &host.bob).await.ok();
    assert_eq!(canvases[1]["role"], "member");
    // Membership is per canvas.
    refused_get(&host.other.0, "/api/v1/me", &host.bob).await;

    // Spent.
    invalid_invite(accept(team, &cy, &token).await);
    // Never issued.
    invalid_invite(accept(team, &cy, "nope").await);
    invalid_invite(accept(team, &cy, &"a".repeat(2000)).await);
    // Expired.
    let expired = invite(team, &host.bob).await;
    let past = (chrono::Utc::now().timestamp() - 1).to_string();
    let hash = expired["token_hash"].as_str().unwrap();
    let sql = "UPDATE us.canvas_invites SET expires_at = ? WHERE token_hash = ?";
    exec(pool, sql, &[&past, hash]).await;
    invalid_invite(accept(team, &cy, expired["token"].as_str().unwrap()).await);
    // Revoked.
    let revoked = invite(team, &host.ada).await;
    let hash = revoked["token_hash"].as_str().unwrap();
    let revoke = format!("/api/v1/canvas/invites/{hash}");
    let reply = call(team, Method::DELETE, &revoke, &host.ada, None).await;
    reply.is(StatusCode::NO_CONTENT);
    invalid_invite(accept(team, &cy, revoked["token"].as_str().unwrap()).await);
    // Issued for another canvas: refused here, still good there.
    let elsewhere = invite_token(&host.other.0, &host.ada).await;
    invalid_invite(accept(team, &cy, &elsewhere).await);
    refused_get(team, "/api/v1/me", &cy).await;
    accept(&host.other.0, &cy, &elsewhere).await.ok();
    refused_get(team, "/api/v1/me", &cy).await;
}

#[tokio::test]
async fn only_an_owner_removes_members_and_a_canvas_keeps_its_last_owner() {
    let host = host().await;
    let team = &host.team.0;
    let token = invite_token(team, &host.ada).await;
    accept(team, &host.bob, &token).await.ok();

    let members = get(team, "/api/v1/canvas/members", &host.bob).await.ok();
    let members = members.as_array().unwrap();
    let seen: Vec<(&str, &str)> = members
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
        let member = members.iter().find(|m| m["display_name"] == name).unwrap();
        member["user_id"].as_str().unwrap().to_string()
    };
    let member = &|id: &str| format!("/api/v1/canvas/members/{id}");

    // A member may invite, but neither remove anyone nor revoke an invite.
    let pending = invite(team, &host.bob).await;
    let hash = pending["token_hash"].as_str().unwrap();
    let revoke = format!("/api/v1/canvas/invites/{hash}");
    for uri in [&member(&id_of("ada")), &member(&id_of("bob")), &revoke] {
        let reply = call(team, Method::DELETE, uri, &host.bob, None).await;
        reply.code(StatusCode::FORBIDDEN, "not_canvas_owner");
    }

    let ada = host.ada.as_str();
    let remove =
        |id: String| async move { call(team, Method::DELETE, &member(&id), ada, None).await };
    let reply = remove(id_of("ada")).await;
    reply.code(StatusCode::CONFLICT, "last_owner");
    remove("nobody".to_string()).await.is(StatusCode::NOT_FOUND);
    remove(id_of("bob")).await.is(StatusCode::NO_CONTENT);
    refused_get(team, "/api/v1/me", &host.bob).await;
    get(team, "/api/v1/me", &host.ada).await.ok();

    // The invite bob issued before his removal admits nobody, him included.
    let cy = login(&host.home, "cy").await;
    let stale = pending["token"].as_str().unwrap();
    let pool = &host.team.1.pool;
    for pass in 0..2 {
        for cookie in [host.bob.as_str(), cy.as_str()] {
            let reply = accept(team, cookie, stale).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "pass {pass}");
            assert_eq!(reply.body["code"], "invalid_invite");
        }
        // Nor would it if it had escaped revocation: its issuer is gone.
        let sql = "UPDATE us.canvas_invites SET revoked_at = NULL WHERE token_hash = ?";
        assert_eq!(exec(pool, sql, &[hash]).await, 1);
    }
    assert_eq!(scalar::<i64>(pool, MEMBER_COUNT, &[]).await, 0);
}

#[tokio::test]
async fn an_invite_accepted_twice_at_once_admits_one_user() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let cy = login(&host.home, "cy").await;
    for _ in 0..8 {
        let token = invite_token(team, &host.ada).await;
        let (a, b) = tokio::join!(accept(team, &host.bob, &token), accept(team, &cy, &token));
        let mut statuses = [a.status, b.status];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::NOT_FOUND]);
        assert_eq!(scalar::<i64>(pool, MEMBER_COUNT, &[]).await, 1);
        exec(
            pool,
            "DELETE FROM us.canvas_members WHERE role = 'member'",
            &[],
        )
        .await;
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
    let users = get(&host.team.0, "/api/v1/users", &host.ada).await.body;
    assert_eq!(names(users), ["ada"]);
    let users = get(&host.home, "/api/v1/users", &host.bob).await.body;
    assert_eq!(names(users), ["ada", "bob"]);
}

#[tokio::test]
async fn a_canvas_outside_the_registry_enforces_no_membership() {
    // Sharing a store with registered canvases, but not registered itself.
    let host = host().await;
    let (stray, _) = host.store.runtime("stray").await;
    get(&stray, "/api/v1/me", &host.bob).await.ok();
    let users = get(&stray, "/api/v1/users", &host.bob).await.body;
    assert_eq!(users.as_array().unwrap().len(), 2);

    // No user store at all: nothing to be a member of.
    let (alone, _) = test_app().await;
    let cookie = login(&alone, "ada").await;
    get(&alone, "/api/v1/me", &cookie).await.ok();
    let reply = get(&alone, "/api/v1/canvas/members", &cookie).await;
    reply.is(StatusCode::NOT_FOUND);
    accept(&alone, &cookie, "nope")
        .await
        .is(StatusCode::NOT_FOUND);
}

/// A body-less, header-less POST to the webhook URL for `token`.
async fn post_webhook(app: &Router, token: &str) -> StatusCode {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/webhooks/{token}"))
        .body(Body::from("{}"))
        .unwrap();
    Api::anon(app).send(request).await.status
}

#[tokio::test]
async fn a_webhook_url_only_delivers_on_its_own_canvas() {
    let host = host().await;
    let pool = &host.team.1.pool;
    let agent = create_test_agent(pool, "target", None).await;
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

    let delivered = || async {
        saturn::db::get_agent_inbox(pool, &agent.id, true)
            .await
            .unwrap()
            .len()
    };
    // Another canvas answers exactly as it does for an unknown token.
    for app in [&host.other.0, &host.home] {
        assert_eq!(post_webhook(app, token).await, StatusCode::ACCEPTED);
        assert_eq!(delivered().await, 0);
    }
    assert_eq!(
        post_webhook(&host.team.0, token).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(delivered().await, 1);
    let reply = call(
        &host.team.0,
        Method::DELETE,
        "/api/v1/canvas",
        &host.ada,
        None,
    )
    .await;
    reply.is(StatusCode::ACCEPTED);
    assert_eq!(
        post_webhook(&host.team.0, token).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        delivered().await,
        1,
        "a webhook racing retirement must not deliver"
    );
}

/// The access check for a browser WebSocket handshake from `origin`.
async fn handshake(app: &Router, cookie: &str, origin: &str) -> StatusCode {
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
    let request = request.body(Body::empty()).unwrap();
    Api::anon(app).send(request).await.status
}

/// What the supervisor asks before it lets a browser's WebSocket through:
/// the handshake carries the login but never the operator grant.
#[tokio::test]
async fn the_access_check_answers_for_a_websocket_handshake() {
    let host = host().await;
    let (ada, bob) = (identity(&host.ada), identity(&host.bob));
    let team = &host.team.0;

    // The grant-less login is not enough for the API itself.
    get(team, "/api/v1/me", ada).await.is(StatusCode::FORBIDDEN);
    let own = TEST_ORIGIN;
    assert_eq!(handshake(team, ada, own).await, StatusCode::NO_CONTENT);
    assert_eq!(handshake(team, bob, own).await, StatusCode::FORBIDDEN);
    // Belonging to another canvas on the host earns nothing here.
    let elsewhere = invite_token(&host.other.0, &host.ada).await;
    accept(&host.other.0, &host.bob, &elsewhere).await.ok();
    let other = &host.other.0;
    assert_eq!(handshake(other, bob, own).await, StatusCode::NO_CONTENT);
    assert_eq!(handshake(team, bob, own).await, StatusCode::FORBIDDEN);
    assert_eq!(handshake(team, "", own).await, StatusCode::UNAUTHORIZED);
    let foreign = handshake(team, ada, "https://elsewhere.example").await;
    assert_eq!(foreign, StatusCode::FORBIDDEN);
    let home = handshake(&host.home, bob, own).await;
    assert_eq!(home, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn members_are_listed_owners_first_then_in_joining_order() {
    let host = host().await;
    let (team, pool) = (&host.team.0, &host.team.1.pool);
    let mut joined = vec![host.bob.clone()];
    for name in ["zed", "cy", "al"] {
        joined.push(login(&host.home, name).await);
    }
    for cookie in &joined {
        let token = invite_token(team, &host.ada).await;
        accept(team, cookie, &token).await.ok();
    }
    // Everyone within the same second: the order still holds.
    exec(pool, "UPDATE us.canvas_members SET added_at = 1", &[]).await;
    let members = get(team, "/api/v1/canvas/members", &host.ada).await.ok();
    let seen: Vec<&str> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["display_name"].as_str().unwrap())
        .collect();
    assert_eq!(seen, ["ada", "bob", "zed", "cy", "al"]);
}
