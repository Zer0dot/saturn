//! Auto-create user on first valid `saturn_session` cookie: `require_auth`
//! provisions a missing users row (edge OAuth is the trust anchor); returning
//! users untouched; invalid cookies 401 without insert; `SYSTEM_USER_ID`
//! always rejected; cookie value stored as `id` verbatim, `display_name`
//! sanitized; `PUT /me/display-name` validates like `/login`.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use tower::ServiceExt;

const TEST_SUB: &str = "100000000000000000001"; // shape of a real Google sub

async fn get_me(app: &axum::Router, cookie: &str) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/me")
                .header("Cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    (status, crate::common::body_json(resp).await)
}

async fn put_display_name(
    app: &axum::Router,
    cookie: &str,
    name: &str,
) -> (StatusCode, serde_json::Value) {
    let body = serde_json::json!({ "display_name": name }).to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/display-name")
                .header("Cookie", cookie)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    (status, crate::common::body_json(resp).await)
}

#[tokio::test]
async fn first_valid_cookie_with_no_user_row_provisions_user() {
    let (app, pool) = crate::common::test_app().await;
    assert!(
        db::get_user(&pool, TEST_SUB).await.unwrap().is_none(),
        "precondition: sub must not exist before request"
    );

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], TEST_SUB);
    // display_name seeds from sub; renamed later via PUT /me/display-name.
    assert_eq!(body["display_name"], TEST_SUB);

    let user = db::get_user(&pool, TEST_SUB).await.unwrap().expect("user");
    assert_eq!(user.id, TEST_SUB);
    assert_eq!(user.display_name, TEST_SUB);
}

#[tokio::test]
async fn returning_user_passes_through_without_churning_display_name() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);

    let (s1, _) = get_me(&app, &cookie).await;
    assert_eq!(s1, StatusCode::OK);

    db::set_user_display_name(&pool, TEST_SUB, "alice")
        .await
        .unwrap();

    // Second request must not revert the renamed display_name to the raw sub.
    let (s2, body) = get_me(&app, &cookie).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(body["display_name"], "alice");
}

#[tokio::test]
async fn invalid_cookie_short_circuits_to_401_without_insert() {
    let (app, pool) = crate::common::test_app().await;
    // Not signed with the test secret.
    let cookie = format!("saturn_session=forged-{}", TEST_SUB);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/me")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    assert!(
        db::get_user(&pool, TEST_SUB).await.unwrap().is_none(),
        "invalid cookie must not provision a user"
    );
}

#[tokio::test]
async fn missing_cookie_returns_401() {
    let (app, _pool) = crate::common::test_app().await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookie_value_equal_to_system_user_id_is_rejected() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(db::SYSTEM_USER_ID);
    let (status, _) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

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
    let (app, _pool) = crate::common::test_app().await;
    let long_id = "a".repeat(120);
    let cookie = crate::common::mint_signed_session_cookie(&long_id);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], long_id);
    let name = body["display_name"].as_str().unwrap();
    assert_eq!(name.chars().count(), 64);
    assert!(name.chars().all(|c| c == 'a'));
}

#[tokio::test]
async fn post_login_display_name_path_still_works() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["display_name"], "test_user");
}

#[tokio::test]
async fn set_display_name_happy_path() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await; // provision

    let (status, body) = put_display_name(&app, &cookie, "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["display_name"], "alice");

    let (_, body2) = get_me(&app, &cookie).await;
    assert_eq!(body2["display_name"], "alice");
}

#[tokio::test]
async fn set_display_name_rejects_empty() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await;
    let (status, body) = put_display_name(&app, &cookie, "   ").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_display_name");
}

#[tokio::test]
async fn set_display_name_rejects_oversize() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await;
    let long = "a".repeat(65);
    let (status, body) = put_display_name(&app, &cookie, &long).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_display_name");
}

#[tokio::test]
async fn set_display_name_rejects_system_reserved() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await;
    let (status, body) = put_display_name(&app, &cookie, "System").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_display_name");
}

#[tokio::test]
async fn set_display_name_rejects_existing_other_user() {
    let (app, _pool) = crate::common::test_app().await;
    // User A takes "alice" via /login; auto-created user B tries to claim it.
    let _cookie_a = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    let cookie_b = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie_b).await;
    let (status, body) = put_display_name(&app, &cookie_b, "alice").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "name_collision");
}

#[tokio::test]
async fn set_display_name_rejects_collision_with_agent() {
    let (app, pool) = crate::common::test_app().await;
    crate::common::create_test_agent(&pool, "Charlie", None).await;

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await;
    let (status, body) = put_display_name(&app, &cookie, "Charlie").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "name_collision");
}

#[tokio::test]
async fn set_display_name_translates_unique_race_to_409() {
    // Pins: UNIQUE violation on rename races must map to 409, not 500. Handler
    // matches the sqlx error by substring — this locks `users.display_name` in
    // that message so a sqlx reword can't silently regress to a 500.
    let pool = crate::common::test_pool().await;
    let _user_a = db::create_user(&pool, "alice").await.unwrap();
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

#[tokio::test]
async fn set_display_name_idempotent_same_name() {
    // Re-setting your own display_name must succeed (pre-check allows own row).
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await;
    let (s1, _) = put_display_name(&app, &cookie, "alice").await;
    assert_eq!(s1, StatusCode::OK);
    let (s2, body) = put_display_name(&app, &cookie, "alice").await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(body["display_name"], "alice");
}

#[tokio::test]
async fn set_display_name_requires_auth() {
    let (app, _pool) = crate::common::test_app().await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/display-name")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"display_name":"alice"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn create_user_with_id_rejects_system_sentinel() {
    let pool = crate::common::test_pool().await;
    let err = db::create_user_with_id(&pool, db::SYSTEM_USER_ID, "anything")
        .await
        .expect_err("must reject sentinel id");
    assert!(matches!(err, db::CreateUserWithIdError::SentinelId));
}

#[tokio::test]
async fn create_user_with_id_sentinel_check_is_case_insensitive() {
    // DB helper must mirror the middleware's eq_ignore_ascii_case sentinel
    // check so callers bypassing it can't graft onto the BYOK system row.
    let pool = crate::common::test_pool().await;
    for variant in ["System", "SYSTEM", "SyStEm"] {
        let err = db::create_user_with_id(&pool, variant, "anything")
            .await
            .expect_err("must reject case-variant of sentinel");
        assert!(
            matches!(err, db::CreateUserWithIdError::SentinelId),
            "expected SentinelId for {variant}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn create_user_with_id_persists_supplied_id() {
    let pool = crate::common::test_pool().await;
    let user = db::create_user_with_id(&pool, "google-sub-abc", "alice")
        .await
        .unwrap();
    assert_eq!(user.id, "google-sub-abc");
    assert_eq!(user.display_name, "alice");

    let fetched = db::get_user(&pool, "google-sub-abc")
        .await
        .unwrap()
        .expect("row should be persisted");
    assert_eq!(fetched.id, "google-sub-abc");
    assert_eq!(fetched.display_name, "alice");
}

#[tokio::test]
async fn create_user_with_id_id_race_returns_winners_row() {
    // Concurrent same-sub inserts: the losing insert must race-recover to the
    // winner's row, not error.
    let pool = crate::common::test_pool().await;
    let winner = db::create_user_with_id(&pool, "google-sub-race", "alice")
        .await
        .unwrap();
    let loser = db::create_user_with_id(&pool, "google-sub-race", "different-name-loser-tried")
        .await
        .expect("loser must race-recover, not error");
    assert_eq!(loser.id, winner.id);
    assert_eq!(loser.display_name, "alice", "loser sees winner's row");
}

#[tokio::test]
async fn create_user_with_id_surfaces_display_name_collision() {
    // display_name held by another id must return typed DisplayNameTaken
    // (caller retries with a fallback), not a silent 500.
    let pool = crate::common::test_pool().await;
    db::create_user(&pool, "alice").await.unwrap();
    let err = db::create_user_with_id(&pool, "google-sub-other", "alice")
        .await
        .expect_err("must surface display_name collision typed");
    assert!(
        matches!(err, db::CreateUserWithIdError::DisplayNameTaken(ref n) if n == "alice"),
        "expected DisplayNameTaken(\"alice\"), got {err:?}"
    );
}

#[tokio::test]
async fn auto_provision_falls_back_when_sub_matches_existing_user_display_name() {
    // Existing user's display_name equals the new sub: auto-create must fall
    // back to a deterministic name, never wedge on UNIQUE with a 500.
    let (app, pool) = crate::common::test_app().await;
    db::create_user(&pool, TEST_SUB).await.unwrap();

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], TEST_SUB);
    let name = body["display_name"].as_str().unwrap();
    assert_ne!(name, TEST_SUB, "must fall back, not 500");
    assert!(
        name.starts_with("user-"),
        "fallback should be `user-<hash>`, got {name}"
    );
}

#[tokio::test]
async fn auto_provision_falls_back_when_sub_matches_active_agent_title() {
    // Active agent title equal to the sub also triggers the fallback —
    // check_user_name_available's cross-namespace invariant holds on auto-create.
    let (app, pool) = crate::common::test_app().await;
    crate::common::create_test_agent(&pool, TEST_SUB, None).await;

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], TEST_SUB);
    assert!(
        body["display_name"].as_str().unwrap().starts_with("user-"),
        "auto-create must fall back when sub collides with active agent title"
    );
}

#[tokio::test]
async fn auto_provision_fallback_is_deterministic_for_same_sub() {
    // Repeat requests for the same sub see the same hash-derived fallback name.
    let (app, pool) = crate::common::test_app().await;
    db::create_user(&pool, TEST_SUB).await.unwrap();
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (_, body1) = get_me(&app, &cookie).await;
    let (_, body2) = get_me(&app, &cookie).await;
    assert_eq!(body1["display_name"], body2["display_name"]);
}
