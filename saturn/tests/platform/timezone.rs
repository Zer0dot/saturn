//! User timezone awareness: the `users.timezone` column, its REST surface
//! (`POST /login` optional `timezone`, `PUT /me/timezone`), and the
//! `get_timezone` tool's registration.

use crate::common::{test_app, test_app_authed, test_pool, Api};
use axum::http::StatusCode;
use saturn::db;
use serde_json::{json, Value};

#[tokio::test]
async fn users_timezone_column_round_trips_and_clears() {
    let pool = test_pool().await;
    let alice = db::create_user(&pool, "alice").await.unwrap();
    assert!(
        alice.timezone.is_none(),
        "newly-created user should have NULL timezone"
    );

    for tz in [Some("America/New_York"), None] {
        db::set_user_timezone(&pool, &alice.id, tz).await.unwrap();
        let reloaded = db::get_user(&pool, &alice.id).await.unwrap().unwrap();
        assert_eq!(reloaded.timezone.as_deref(), tz);
    }
}

#[tokio::test]
async fn login_validates_optional_timezone() {
    let (app, pool) = test_app().await;
    for (name, tz, status, stored) in [
        (
            "alice",
            "Europe/Berlin",
            StatusCode::OK,
            Some("Europe/Berlin"),
        ),
        ("bob", "Atlantis/MiddleEarth", StatusCode::BAD_REQUEST, None),
    ] {
        let body = json!({ "display_name": name, "timezone": tz });
        Api::anon(&app).post("/api/v1/login", body).await.is(status);
        if let Some(stored) = stored {
            let user = db::get_user_by_name(&pool, name).await.unwrap().unwrap();
            assert_eq!(user.timezone.as_deref(), Some(stored), "{tz}");
        }
    }
}

#[tokio::test]
async fn put_me_timezone_sets_rejects_invalid_requires_auth_and_clears() {
    let (app, pool, cookie) = test_app_authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let authed = Api::new(&app, &cookie);
    let anon = Api::anon(&app);

    for (api, tz, status, stored) in [
        (
            &authed,
            json!("Asia/Tokyo"),
            StatusCode::NO_CONTENT,
            Some("Asia/Tokyo"),
        ),
        (
            &authed,
            json!("Mars/Olympus"),
            StatusCode::BAD_REQUEST,
            Some("Asia/Tokyo"),
        ),
        (
            &anon,
            json!("America/Los_Angeles"),
            StatusCode::UNAUTHORIZED,
            Some("Asia/Tokyo"),
        ),
        (&authed, Value::Null, StatusCode::NO_CONTENT, None),
    ] {
        api.put("/api/v1/me/timezone", json!({ "timezone": tz }))
            .await
            .is(status);
        let after = db::get_user(&pool, &user.id).await.unwrap().unwrap();
        assert_eq!(after.timezone.as_deref(), stored, "after PUT {tz}");
    }
}

#[test]
fn get_timezone_is_registered_and_schedule_tools_point_at_it() {
    assert!(
        saturn::tools::builtin_tool_names().contains(&"get_timezone"),
        "get_timezone must appear in builtin_tool_names()"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter().any(|t| t.name.as_str() == "get_timezone"),
        "get_timezone must appear in get_tool_definitions()"
    );
    for tool_name in ["create_schedule", "update_schedule"] {
        let tool = defs
            .iter()
            .find(|t| t.name.as_str() == tool_name)
            .unwrap_or_else(|| panic!("{tool_name} must be registered"));
        let schema = serde_json::to_string(&tool.schema).unwrap();
        assert!(
            schema.contains("get_timezone"),
            "{tool_name} cron-param description must point at get_timezone"
        );
    }
}

/// Pins chrono-tz DST: NY must be UTC-5 in winter, UTC-4 in summer.
#[test]
fn chrono_tz_dst_offset_changes_across_spring_forward() {
    use chrono::{Offset, TimeZone};
    use chrono_tz::America::New_York;

    let offset = |month| {
        let local = New_York.with_ymd_and_hms(2024, month, 15, 12, 0, 0);
        local.unwrap().offset().fix().local_minus_utc()
    };
    assert_eq!(offset(1), -5 * 3600, "Jan 15 NY = UTC-5");
    assert_eq!(offset(7), -4 * 3600, "Jul 15 NY = UTC-4");
}
