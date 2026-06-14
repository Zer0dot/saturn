//! Auto-create user on first valid `saturn_session` cookie.
//!
//! Locks the contract in `(private notes)`:
//! - `require_auth` accepts a verified cookie whose id has no users row by
//!   provisioning one on the fly (the edge OAuth flow is the trust anchor).
//! - Returning users pass through untouched (no display_name churn).
//! - Invalid cookies short-circuit to 401 without inserting anything.
//! - `SYSTEM_USER_ID` is rejected regardless of cookie validity.
//! - The cookie value is stored as `id` verbatim; `display_name` is
//!   sanitized (control chars stripped, length capped, empty → `"user"`).
//! - `PUT /api/v1/me/display-name` validates input identically to `/login`.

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

// ---- require_auth auto-create branch ----

#[tokio::test]
async fn first_valid_cookie_with_no_user_row_provisions_user() {
    let (app, pool) = crate::common::test_app().await;
    // No user row exists yet for this sub.
    assert!(
        db::get_user(&pool, TEST_SUB).await.unwrap().is_none(),
        "precondition: sub must not exist before request"
    );

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], TEST_SUB);
    // Initial display_name seeds from the sub (which is a clean numeric
    // string). Friend renames via PUT /me/display-name post-login.
    assert_eq!(body["display_name"], TEST_SUB);

    // Row is now persisted.
    let user = db::get_user(&pool, TEST_SUB).await.unwrap().expect("user");
    assert_eq!(user.id, TEST_SUB);
    assert_eq!(user.display_name, TEST_SUB);
}

#[tokio::test]
async fn returning_user_passes_through_without_churning_display_name() {
    let (app, pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);

    // First request provisions the user.
    let (s1, _) = get_me(&app, &cookie).await;
    assert_eq!(s1, StatusCode::OK);

    // Friend renames.
    db::set_user_display_name(&pool, TEST_SUB, "alice")
        .await
        .unwrap();

    // Second request must NOT overwrite the renamed display_name back to
    // the raw sub — that's the bug to guard against.
    let (s2, body) = get_me(&app, &cookie).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(body["display_name"], "alice");
}

#[tokio::test]
async fn invalid_cookie_short_circuits_to_401_without_insert() {
    let (app, pool) = crate::common::test_app().await;
    // Hand-crafted invalid cookie value (not signed with the test secret).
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

    // No user row created.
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

    // The sentinel row exists (seeded by ensure_system_user) but the
    // middleware must NOT have injected it as the request's user.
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

// ---- POST /login still works after the auto-create branch lands ----

#[tokio::test]
async fn post_login_display_name_path_still_works() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["display_name"], "test_user");
}

// ---- PUT /me/display-name ----

#[tokio::test]
async fn set_display_name_happy_path() {
    let (app, _pool) = crate::common::test_app().await;
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let _ = get_me(&app, &cookie).await; // provision

    let (status, body) = put_display_name(&app, &cookie, "alice").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["display_name"], "alice");

    // /me reflects the change.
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
    // User A logs in via /login and takes the name "alice".
    let _cookie_a = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    // User B provisioned via auto-create tries to claim "alice".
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
    // Drives the post-UPDATE `users.display_name` UNIQUE→409 branch in
    // `set_my_display_name`. This branch is the rename-race backstop the
    // pre-check can't catch atomically: if user B inserts display_name
    // ="alice" between user A's pre-check and UPDATE, the UPDATE fails
    // UNIQUE. We must surface 409, not 500.
    //
    // Property assertion (not behavioral) — falls back per Rule 11's
    // "dependency-surface" exception: an HTTP-level concurrent-PUT race
    // is unreliable in-test, and the handler's match condition is a
    // substring check against the sqlx-emitted error message. We lock
    // that substring HERE so a sqlx 0.8 patch or libsqlite3-sys bump
    // that reworded the error text breaks this test before the silent
    // 500-on-race regression reaches prod. Pair-locked with the same
    // substring in `set_my_display_name`.
    let pool = crate::common::test_pool().await;
    let _user_a = db::create_user(&pool, "alice").await.unwrap();
    let user_b = db::create_user(&pool, "bob").await.unwrap();
    // user_b tries to rename to user_a's name.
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
    // Setting the same display_name you already have must succeed — the
    // get_user_by_name pre-check explicitly allows the existing row.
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

// ---- db helper unit-ish tests (run against in-memory pool) ----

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
    // Defense-in-depth: the middleware uses eq_ignore_ascii_case to reject
    // sentinel cookies; the DB helper must mirror so a future caller
    // bypassing the middleware cannot graft onto the BYOK system row via
    // "SYSTEM" / "System" / "sYsTeM".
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
    // Two concurrent first-requests for the same fresh sub: both `get_user`
    // see None, both call create_user_with_id. The loser must not error;
    // it must SELECT and return the winner's row so the caller (middleware)
    // can proceed cleanly. Closes audit pass-1 MED race-on-concurrent-first.
    let pool = crate::common::test_pool().await;
    // Winner inserts first.
    let winner = db::create_user_with_id(&pool, "google-sub-race", "alice")
        .await
        .unwrap();
    // Loser races in with a different display_name but the same id.
    let loser = db::create_user_with_id(&pool, "google-sub-race", "different-name-loser-tried")
        .await
        .expect("loser must race-recover, not error");
    assert_eq!(loser.id, winner.id);
    assert_eq!(loser.display_name, "alice", "loser sees winner's row");
}

#[tokio::test]
async fn create_user_with_id_surfaces_display_name_collision() {
    // A pre-existing user already holds "alice". A new user with a
    // DIFFERENT id tries to insert with display_name "alice". The helper
    // must return DisplayNameTaken so the caller can retry with a fallback;
    // it must NOT silently 500.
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

// ---- middleware auto-provision: collision-aware fallback ----

#[tokio::test]
async fn auto_provision_falls_back_when_sub_matches_existing_user_display_name() {
    // A /login user took display_name = a numeric string that happens to
    // match a future Google sub. The friend's auto-create must NOT 500;
    // it must pick a deterministic fallback name so they're never wedged.
    // Closes audit pass-1 HIGH on display_name UNIQUE wedge.
    let (app, pool) = crate::common::test_app().await;
    db::create_user(&pool, TEST_SUB).await.unwrap();

    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (status, body) = get_me(&app, &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], TEST_SUB);
    // The auto-created user got a fallback name distinct from the colliding
    // legacy user's name.
    let name = body["display_name"].as_str().unwrap();
    assert_ne!(name, TEST_SUB, "must fall back, not 500");
    assert!(
        name.starts_with("user-"),
        "fallback should be `user-<hash>`, got {name}"
    );
}

#[tokio::test]
async fn auto_provision_falls_back_when_sub_matches_active_agent_title() {
    // Cross-namespace symmetry: an active agent already holds a title
    // equal to the friend's sub. Without the cross-namespace pre-check,
    // the auto-create succeeds but the user has a display_name that
    // collides with an agent — violating check_user_name_available's
    // invariant. Closes audit pass-1 LOW on asymmetric check.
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
    // Two requests for the same sub (after the row already exists) must
    // see the same display_name. Implied by the persistent row, but
    // explicit here to lock the deterministic hash-derived fallback shape.
    let (app, pool) = crate::common::test_app().await;
    db::create_user(&pool, TEST_SUB).await.unwrap();
    let cookie = crate::common::mint_signed_session_cookie(TEST_SUB);
    let (_, body1) = get_me(&app, &cookie).await;
    let (_, body2) = get_me(&app, &cookie).await;
    assert_eq!(body1["display_name"], body2["display_name"]);
}
