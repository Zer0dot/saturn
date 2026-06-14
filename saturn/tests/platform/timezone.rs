//! Tests for user timezone awareness — `users.timezone` column, REST surface
//! (`POST /login` optional `timezone`, `PUT /me/timezone`), and the
//! `get_timezone` tool's resolution + DST behavior.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use tower::ServiceExt;

#[tokio::test]
async fn users_timezone_round_trip_and_invalid_rejected() {
    let pool = crate::common::test_pool().await;

    let alice = db::create_user(&pool, "alice").await.unwrap();
    assert!(
        alice.timezone.is_none(),
        "newly-created user should have NULL timezone"
    );

    db::set_user_timezone(&pool, &alice.id, Some("America/New_York"))
        .await
        .unwrap();
    let reloaded = db::get_user(&pool, &alice.id).await.unwrap().unwrap();
    assert_eq!(reloaded.timezone.as_deref(), Some("America/New_York"));

    // Clearing
    db::set_user_timezone(&pool, &alice.id, None).await.unwrap();
    let cleared = db::get_user(&pool, &alice.id).await.unwrap().unwrap();
    assert!(cleared.timezone.is_none());
}

#[tokio::test]
async fn login_accepts_optional_timezone() {
    let (app, pool) = crate::common::test_app().await;

    let body = serde_json::json!({
        "display_name": "alice",
        "timezone": "Europe/Berlin"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let user = db::get_user_by_name(&pool, "alice").await.unwrap().unwrap();
    assert_eq!(user.timezone.as_deref(), Some("Europe/Berlin"));
}

#[tokio::test]
async fn login_rejects_invalid_timezone() {
    let (app, _pool) = crate::common::test_app().await;

    let body = serde_json::json!({
        "display_name": "alice",
        "timezone": "Atlantis/MiddleEarth"
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_me_timezone_happy_invalid_unauth() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let alice_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Happy: valid IANA, returns 204, persists.
    let body = serde_json::json!({ "timezone": "Asia/Tokyo" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/timezone")
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let after = db::get_user(&pool, &alice_id).await.unwrap().unwrap();
    assert_eq!(after.timezone.as_deref(), Some("Asia/Tokyo"));

    // Invalid: returns 400.
    let body = serde_json::json!({ "timezone": "Mars/Olympus" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/timezone")
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Persisted value unchanged.
    let still = db::get_user(&pool, &alice_id).await.unwrap().unwrap();
    assert_eq!(still.timezone.as_deref(), Some("Asia/Tokyo"));

    // Unauth: no cookie → 401.
    let body = serde_json::json!({ "timezone": "America/Los_Angeles" });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/timezone")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn put_me_timezone_clears_when_null() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let alice_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    db::set_user_timezone(&pool, &alice_id, Some("UTC"))
        .await
        .unwrap();

    let body = serde_json::json!({ "timezone": null });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/v1/me/timezone")
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let cleared = db::get_user(&pool, &alice_id).await.unwrap().unwrap();
    assert!(cleared.timezone.is_none());
}

#[test]
fn get_timezone_tool_is_registered() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"get_timezone"),
        "get_timezone must appear in builtin_tool_names()"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter().any(|t| t.name.as_str() == "get_timezone"),
        "get_timezone must appear in get_tool_definitions()"
    );
}

#[test]
fn schedule_tool_descriptions_point_at_get_timezone() {
    let defs = saturn::tools::get_tool_definitions();
    for tool_name in ["create_schedule", "update_schedule"] {
        let t = defs
            .iter()
            .find(|t| t.name.as_str() == tool_name)
            .unwrap_or_else(|| panic!("{} must be registered", tool_name));
        let schema_str = serde_json::to_string(&t.schema).unwrap_or_default();
        assert!(
            schema_str.contains("get_timezone"),
            "{} cron-param description must point at get_timezone for local-time conversion",
            tool_name
        );
    }
}

/// `chrono-tz` resolves DST automatically. Spring-forward in the US East zone
/// happens around 2024-03-10. Pick two timestamps on either side of that
/// boundary and verify the offset differs by 60 minutes — guards against
/// regressions where someone replaces chrono-tz with a fixed-offset shortcut.
#[test]
fn chrono_tz_dst_offset_changes_across_spring_forward() {
    use chrono::{Offset, TimeZone};
    use chrono_tz::America::New_York;

    let winter = New_York.with_ymd_and_hms(2024, 1, 15, 12, 0, 0).unwrap();
    let summer = New_York.with_ymd_and_hms(2024, 7, 15, 12, 0, 0).unwrap();
    let winter_off = winter.offset().fix().local_minus_utc();
    let summer_off = summer.offset().fix().local_minus_utc();

    assert_eq!(winter_off, -5 * 3600, "Jan 15 NY = UTC-5");
    assert_eq!(summer_off, -4 * 3600, "Jul 15 NY = UTC-4");
    assert_eq!(
        summer_off - winter_off,
        3600,
        "DST shift should be exactly +1h"
    );
}
