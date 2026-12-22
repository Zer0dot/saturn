mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{json_req, Api, Reply};
use proptest::prelude::*;
use saturn::db;
use saturn::tools::mcp_catalog::find_by_slug;
use serde_json::{json, Value};
use sqlx::SqlitePool;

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

async fn send(api: &Api, method: Method, path: &str) -> Reply {
    let body = (method == Method::PUT).then(|| json!({"allow_any_destination": true}));
    api.call(method, path, body).await
}

async fn assert_grant(api: &Api, path: &str, expected: bool) {
    let reply = api.get(path).await;
    assert_eq!(reply.header("cache-control"), "no-store");
    assert_eq!(reply.ok(), json!({"allow_any_destination": expected}));
}

#[tokio::test]
async fn communication_consent_requires_explicit_true_and_revokes_idempotently() {
    let (api, pool) = Api::authed().await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let connector = telegram_connector(&pool, &user.id).await;
    let path = endpoint(&connector);
    assert_grant(&api, &path, false).await;

    for body in [
        "{}",
        "[true]",
        r#"{"allow_any_chat":true}"#,
        r#"{"allow_any_destination":false}"#,
        r#"{"allow_any_destination":"true"}"#,
        r#"{"allow_any_destination":true,"allow_any_destination":true}"#,
        r#"{"allow_any_destination":true,"credential_hash":"do-not-echo"}"#,
    ] {
        let (parts, _) = json_req(Method::PUT, &path, &api.cookie, &json!(null)).into_parts();
        let reply = api.send(Request::from_parts(parts, Body::from(body))).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            reply.body,
            json!({
                "code": "invalid_body",
                "error": "expected {\"allow_any_destination\": true}",
            }),
            "{body}"
        );
    }
    assert_grant(&api, &path, false).await;

    send(&api, Method::PUT, &endpoint("*"))
        .await
        .is(StatusCode::NOT_FOUND);
    send(&api, Method::PUT, &path)
        .await
        .is(StatusCode::NO_CONTENT);
    assert_grant(&api, &path, true).await;

    let legacy = format!("/api/v1/settings/tool-approval/telegram-grants/{connector}");
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let body = json!({"allow_any_chat": true});
        api.call(method, &legacy, Some(body))
            .await
            .is(StatusCode::NOT_FOUND);
    }
    assert_grant(&api, &path, true).await;

    for _ in 0..2 {
        send(&api, Method::DELETE, &path)
            .await
            .is(StatusCode::NO_CONTENT);
    }
    assert_grant(&api, &path, false).await;
}

#[tokio::test]
async fn communication_consent_requires_both_operator_authority_and_canvas_membership() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("registry-fixture.sqlite");
    let config = common::test_config();
    let (home, state) =
        common::test_app_on_user_store(config.clone(), dir.path(), &store, "default").await;
    let owner_cookie = Api::login(&home, "owner").await.cookie;
    let outsider_cookie = Api::login(&home, "outsider").await.cookie;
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
    let owner = Api::new(&app, &owner_cookie);

    for method in [Method::GET, Method::PUT, Method::DELETE] {
        send(&Api::new(&app, operator_only), method.clone(), &path)
            .await
            .is(StatusCode::UNAUTHORIZED);
        send(&Api::new(&app, member_only), method.clone(), &path)
            .await
            .code(StatusCode::FORBIDDEN, "human_authority_required");
        send(&Api::new(&app, &outsider_cookie), method, &path)
            .await
            .code(StatusCode::FORBIDDEN, "not_canvas_member");
    }
    assert_grant(&owner, &path, false).await;
    send(&owner, Method::PUT, &path)
        .await
        .is(StatusCode::NO_CONTENT);
    assert_grant(&owner, &path, true).await;
}

#[test]
fn communication_consent_accepts_only_the_exact_true_object() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (api, _) = runtime.block_on(Api::authed());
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
            // The invalid target trips runtime validation only after the request body passes.
            let expected = if body == json!({"allow_any_destination": true}) {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            let reply = runtime.block_on(api.put(&path, body));
            prop_assert_eq!(reply.status, expected);
            Ok(())
        })
        .unwrap();
}
