mod common;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::Router;
use common::{body_json, json_req, make_test_cookie, req, test_app_authed};
use proptest::prelude::*;
use saturn::db;
use saturn::tools::mcp_catalog::find_by_slug;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tower::ServiceExt;

async fn telegram_connector(pool: &SqlitePool, credential_owner: &str) -> String {
    let agent = common::create_test_agent(pool, "telegram-agent", None).await;
    let catalog = find_by_slug("telegram").unwrap();
    let watcher = catalog.watcher.unwrap();
    let mut watcher_config = json!({
        "poll_command": watcher.poll_command,
        "interval_seconds": watcher.interval_seconds,
        "on_fire_message": watcher.on_fire_message,
        "persistent": watcher.persistent,
        "priority": watcher.priority,
        "http_poll": watcher.http_poll,
        "catalog_origin": { "slug": "telegram", "watcher_delivery_version": 1 },
    });
    let watcher = db::create_attached_integration(
        pool,
        &db::NewAttachedIntegration::by_agent(
            "watcher",
            "telegram-watcher",
            &watcher_config.to_string(),
            &agent.id,
        ),
    )
    .await
    .unwrap();
    let lookup = format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id);
    let credential = db::create_credential(
        pool,
        credential_owner,
        &lookup,
        saturn::credentials::encrypt(&common::test_credential_key(), "123:fixture-only-bot"),
    )
    .await
    .unwrap();
    watcher_config["credential_refs"] = json!([{
        "name": "TELEGRAM_BOT_TOKEN",
        "source_credential_id": credential.id,
        "source_credential_name": lookup,
    }]);
    db::update_integration(
        pool,
        &watcher.id,
        None,
        Some(&watcher_config.to_string()),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let http = catalog.http_integration.unwrap();
    let config = json!({
        "url": http.url,
        "method": http.method,
        "headers": http.headers,
        "body_schema": http.body_schema,
        "auth_kind": http.auth_kind,
        "tool_name": http.tool_name,
        "tool_description": http.tool_description,
        "credential_status": "set",
        "credential_lookup_name": lookup,
        "response_mode": "inline",
    });
    db::create_attached_integration(
        pool,
        &db::NewAttachedIntegration::by_agent(
            "http",
            "telegram-tool",
            &config.to_string(),
            &agent.id,
        ),
    )
    .await
    .unwrap()
    .id
}

fn endpoint(integration_id: &str) -> String {
    format!("/api/v1/settings/tool-approval/communication-grants/{integration_id}")
}

async fn send(app: &Router, method: Method, path: &str, cookie: &str) -> Response {
    let request = if method == Method::PUT {
        json_req(
            method,
            path,
            cookie,
            &json!({"allow_any_destination": true}),
        )
    } else {
        req(method, path, cookie)
    };
    app.clone().oneshot(request).await.unwrap()
}

async fn assert_grant(app: &Router, path: &str, cookie: &str, expected: bool) {
    let response = send(app, Method::GET, path, cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        body_json(response).await,
        json!({"allow_any_destination": expected})
    );
}

#[tokio::test]
async fn communication_consent_requires_explicit_true_and_revokes_idempotently() {
    let (app, pool, cookie) = test_app_authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let connector = telegram_connector(&pool, &user.id).await;
    let path = endpoint(&connector);
    assert_grant(&app, &path, &cookie, false).await;

    for body in [
        "{}",
        "[true]",
        r#"{"allow_any_chat":true}"#,
        r#"{"allow_any_destination":false}"#,
        r#"{"allow_any_destination":"true"}"#,
        r#"{"allow_any_destination":true,"allow_any_destination":true}"#,
        r#"{"allow_any_destination":true,"credential_hash":"do-not-echo"}"#,
    ] {
        let (parts, _) = json_req(Method::PUT, &path, &cookie, &json!(null)).into_parts();
        let response = app
            .clone()
            .oneshot(axum::http::Request::from_parts(parts, Body::from(body)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body_json(response).await,
            json!({
                "code": "invalid_body",
                "error": "expected {\"allow_any_destination\": true}",
            })
        );
    }
    assert_grant(&app, &path, &cookie, false).await;

    let wildcard = endpoint("*");
    assert_eq!(
        send(&app, Method::PUT, &wildcard, &cookie).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&app, Method::PUT, &path, &cookie).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_grant(&app, &path, &cookie, true).await;

    let legacy = format!("/api/v1/settings/tool-approval/telegram-grants/{connector}");
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let response = app
            .clone()
            .oneshot(json_req(
                method,
                &legacy,
                &cookie,
                &json!({"allow_any_chat": true}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_grant(&app, &path, &cookie, true).await;

    for _ in 0..2 {
        assert_eq!(
            send(&app, Method::DELETE, &path, &cookie).await.status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_grant(&app, &path, &cookie, false).await;
}

#[tokio::test]
async fn communication_consent_requires_both_operator_authority_and_canvas_membership() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("registry-fixture.sqlite");
    let config = common::test_config();
    let (home, state) =
        common::test_app_on_user_store(config.clone(), dir.path(), &store, "default").await;
    let owner_cookie = make_test_cookie(&home, "owner").await.unwrap();
    let outsider_cookie = make_test_cookie(&home, "outsider").await.unwrap();
    let owner = db::get_user_by_name(&state.pool, "owner")
        .await
        .unwrap()
        .unwrap();
    let canvas = db::create_canvas(&state.pool, "Restricted", &owner.id)
        .await
        .unwrap();
    let (app, state) = common::test_app_on_user_store(config, dir.path(), &store, &canvas.id).await;
    let path = endpoint(&telegram_connector(&state.pool, &owner.id).await);
    let (member_only, operator_only) = owner_cookie.split_once("; ").unwrap();

    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let unauthenticated = send(&app, method.clone(), &path, operator_only).await;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        let no_authority = send(&app, method.clone(), &path, member_only).await;
        assert_eq!(no_authority.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_json(no_authority).await["code"],
            "human_authority_required"
        );
        let nonmember = send(&app, method, &path, &outsider_cookie).await;
        assert_eq!(nonmember.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(nonmember).await["code"], "not_canvas_member");
    }
    assert_grant(&app, &path, &owner_cookie, false).await;
    assert_eq!(
        send(&app, Method::PUT, &path, &owner_cookie).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_grant(&app, &path, &owner_cookie, true).await;
}

#[test]
fn communication_consent_accepts_only_the_exact_true_object() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (app, _, cookie) = runtime.block_on(test_app_authed());
    let path = endpoint("*");
    let values = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<String>().prop_map(Value::String),
    ]
    .prop_recursive(3, 20, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map(any::<String>(), inner, 0..4)
                .prop_map(|entries| Value::Object(entries.into_iter().collect())),
        ]
    });
    let bodies = prop_oneof![
        values.clone(),
        values
            .clone()
            .prop_map(|value| json!({"allow_any_destination": value})),
        values.prop_map(|extra| json!({"allow_any_destination": true, "extra": extra})),
    ];
    proptest::test_runner::TestRunner::default()
        .run(&bodies, |body| {
            let response = runtime
                .block_on(
                    app.clone()
                        .oneshot(json_req(Method::PUT, &path, &cookie, &body)),
                )
                .unwrap();
            // The invalid target trips runtime validation only after the request body passes.
            let expected = if body == json!({"allow_any_destination": true}) {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            prop_assert_eq!(response.status(), expected);
            Ok(())
        })
        .unwrap();
}
