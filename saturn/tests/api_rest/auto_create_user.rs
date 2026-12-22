//! Auto-create user on first valid session cookie: `require_auth`
//! provisions a missing users row (edge OAuth is the trust anchor); returning
//! users untouched; invalid cookies 401 without insert; `SYSTEM_USER_ID`
//! always rejected; cookie value stored as `id` verbatim, `display_name`
//! sanitized; `PUT /me/display-name` validates like `/login`.

use crate::common::{
    create_test_agent, mint_signed_session_cookie, test_app, test_pool, Api, Reply,
};
use axum::http::StatusCode;
use axum::Router;
use saturn::db;
use serde_json::json;

const TEST_SUB: &str = "100000000000000000001"; // shape of a real Google sub

/// A signed session for `id`, as the edge would mint it.
fn edge_user(app: &Router, id: &str) -> Api {
    Api::new(app, &mint_signed_session_cookie(id))
}

async fn put_display_name(user: &Api, name: &str) -> Reply {
    let body = json!({ "display_name": name });
    user.put("/api/v1/me/display-name", body).await
}

#[tokio::test]
async fn first_valid_cookie_provisions_user_and_returning_user_keeps_name() {
    let (app, pool) = test_app().await;
    assert!(
        db::get_user(&pool, TEST_SUB).await.unwrap().is_none(),
        "precondition: sub must not exist before request"
    );

    let user = edge_user(&app, TEST_SUB);
    let me = user.get("/api/v1/me").await.ok();
    assert_eq!(me["id"], TEST_SUB);
    // display_name seeds from sub; renamed later via PUT /me/display-name.
    assert_eq!(me["display_name"], TEST_SUB);
    let row = db::get_user(&pool, TEST_SUB).await.unwrap().expect("user");
    assert_eq!(row.id, TEST_SUB);
    assert_eq!(row.display_name, TEST_SUB);

    db::set_user_display_name(&pool, TEST_SUB, "alice")
        .await
        .unwrap();
    // Second request must not revert the renamed display_name to the raw sub.
    let me = user.get("/api/v1/me").await.ok();
    assert_eq!(me["display_name"], "alice");
}

#[tokio::test]
async fn invalid_cookie_short_circuits_to_401_without_insert() {
    let (app, pool) = test_app().await;
    // Not signed with the test secret.
    let forged = Api::new(&app, &format!("__Host-saturn_session=forged-{TEST_SUB}"));
    forged.get("/api/v1/me").await.is(StatusCode::UNAUTHORIZED);
    assert!(
        db::get_user(&pool, TEST_SUB).await.unwrap().is_none(),
        "invalid cookie must not provision a user"
    );
}

#[tokio::test]
async fn cookie_value_equal_to_system_user_id_is_rejected() {
    let (app, pool) = test_app().await;
    let system = edge_user(&app, db::SYSTEM_USER_ID);
    system.get("/api/v1/me").await.is(StatusCode::FORBIDDEN);

    // Sentinel row (seeded by ensure_system_user) must never become the request's user.
    let system = db::get_user(&pool, db::SYSTEM_USER_ID)
        .await
        .unwrap()
        .expect("sentinel must exist");
    assert_eq!(system.id, db::SYSTEM_USER_ID);
    assert_eq!(system.display_name, db::SYSTEM_USER_ID);
}

#[tokio::test]
async fn long_cookie_value_truncates_display_name_to_max() {
    let (app, _pool) = test_app().await;
    let long_id = "a".repeat(120);
    let me = edge_user(&app, &long_id).get("/api/v1/me").await.ok();
    assert_eq!(me["id"], long_id);
    let name = me["display_name"].as_str().unwrap();
    assert_eq!(name.chars().count(), 64);
    assert!(name.chars().all(|c| c == 'a'));
}

/// `PUT /me/display-name` validates like `/login`, refuses names held by
/// another user or an agent, allows re-setting your own name, and needs auth.
#[tokio::test]
async fn set_display_name_validates_and_persists() {
    let (app, pool) = test_app().await;
    // User A takes "alice" via /login; auto-created user B tries to claim it.
    Api::login(&app, "alice").await;
    create_test_agent(&pool, "Charlie", None).await;
    let user = edge_user(&app, TEST_SUB);
    user.get("/api/v1/me").await.ok();

    let oversize = "a".repeat(65);
    for (name, status, code) in [
        ("   ", StatusCode::BAD_REQUEST, "invalid_display_name"),
        (
            oversize.as_str(),
            StatusCode::BAD_REQUEST,
            "invalid_display_name",
        ),
        ("System", StatusCode::BAD_REQUEST, "invalid_display_name"),
        ("alice", StatusCode::CONFLICT, "name_collision"),
        ("Charlie", StatusCode::CONFLICT, "name_collision"),
    ] {
        let reply = put_display_name(&user, name).await;
        assert_eq!(reply.status, status, "{name:?}: {}", reply.text);
        assert_eq!(reply.body["code"], code, "{name:?}");
    }

    for _ in 0..2 {
        let body = put_display_name(&user, "dana").await.ok();
        assert_eq!(body["display_name"], "dana");
    }
    let me = user.get("/api/v1/me").await.ok();
    assert_eq!(me["display_name"], "dana");

    put_display_name(&Api::anon(&app), "dana")
        .await
        .is(StatusCode::UNAUTHORIZED);
}

/// Pins: UNIQUE violation on rename races must map to 409, not 500. Handler
/// matches the sqlx error by substring — this locks `users.display_name` in
/// that message so a sqlx reword can't silently regress to a 500.
#[tokio::test]
async fn set_display_name_translates_unique_race_to_409() {
    let pool = test_pool().await;
    db::create_user(&pool, "alice").await.unwrap();
    let user_b = db::create_user(&pool, "bob").await.unwrap();
    let err = db::set_user_display_name(&pool, &user_b.id, "alice")
        .await
        .expect_err("must hit UNIQUE constraint");
    let sqlx::Error::Database(db_err) = err else {
        panic!("expected sqlx::Error::Database, got: {err:?}");
    };
    assert!(
        db_err.message().contains("users.display_name"),
        "predicate-locked substring `users.display_name` must appear in sqlx error message; got: {}",
        db_err.message()
    );
}

/// The DB helper mirrors the middleware's eq_ignore_ascii_case sentinel
/// check so callers bypassing it can't graft onto the BYOK system row.
#[tokio::test]
async fn create_user_with_id_rejects_system_sentinel_in_any_case() {
    let pool = test_pool().await;
    for variant in [db::SYSTEM_USER_ID, "System", "SYSTEM", "SyStEm"] {
        let err = db::create_user_with_id(&pool, variant, "anything")
            .await
            .expect_err("must reject case-variant of sentinel");
        assert!(
            matches!(err, db::CreateUserWithIdError::SentinelId),
            "expected SentinelId for {variant}, got {err:?}"
        );
    }
}

/// The supplied id persists verbatim; a concurrent same-id insert
/// race-recovers to the winner's row instead of erroring.
#[tokio::test]
async fn create_user_with_id_persists_id_and_race_returns_winners_row() {
    let pool = test_pool().await;
    let winner = db::create_user_with_id(&pool, "google-sub-abc", "alice")
        .await
        .unwrap();
    assert_eq!(winner.id, "google-sub-abc");
    assert_eq!(winner.display_name, "alice");
    let fetched = db::get_user(&pool, "google-sub-abc")
        .await
        .unwrap()
        .expect("row should be persisted");
    assert_eq!(fetched.id, "google-sub-abc");
    assert_eq!(fetched.display_name, "alice");

    let loser = db::create_user_with_id(&pool, "google-sub-abc", "different-name-loser-tried")
        .await
        .expect("loser must race-recover, not error");
    assert_eq!(loser.id, winner.id);
    assert_eq!(loser.display_name, "alice", "loser sees winner's row");
}

/// A display_name held by another id returns typed DisplayNameTaken (caller
/// retries with a fallback), not a silent 500.
#[tokio::test]
async fn create_user_with_id_surfaces_display_name_collision() {
    let pool = test_pool().await;
    db::create_user(&pool, "alice").await.unwrap();
    let err = db::create_user_with_id(&pool, "google-sub-other", "alice")
        .await
        .expect_err("must surface display_name collision typed");
    assert!(
        matches!(err, db::CreateUserWithIdError::DisplayNameTaken(ref n) if n == "alice"),
        "expected DisplayNameTaken(\"alice\"), got {err:?}"
    );
}

/// A sub equal to an existing user's display_name or an active agent's title
/// (check_user_name_available's cross-namespace invariant) makes auto-create
/// fall back to a deterministic `user-<hash>` name, never a UNIQUE 500.
#[tokio::test]
async fn auto_provision_falls_back_deterministically_on_name_collision() {
    let (user_holds_name, pool) = test_app().await;
    db::create_user(&pool, TEST_SUB).await.unwrap();
    let (agent_holds_name, pool) = test_app().await;
    create_test_agent(&pool, TEST_SUB, None).await;

    for (collider, app) in [("user", user_holds_name), ("agent", agent_holds_name)] {
        let user = edge_user(&app, TEST_SUB);
        let first = user.get("/api/v1/me").await.ok();
        assert_eq!(first["id"], TEST_SUB, "{collider}");
        let name = first["display_name"].as_str().unwrap();
        assert!(
            name.starts_with("user-"),
            "{collider}: fallback should be `user-<hash>`, got {name}"
        );
        let again = user.get("/api/v1/me").await.ok();
        assert_eq!(again["display_name"], first["display_name"], "{collider}");
    }
}
