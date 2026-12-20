//! Locks the `private_host_grant` callback: Approve records the (host, ip)
//! pairs, Deny records nothing, and a payload carrying a hard-denied address
//! is refused even though the tool would never have minted one. Exercises the
//! real `handle_callback_response` → `handle_private_host_grant` dispatch.

use crate::common::{create_test_agent, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request};
use saturn::db;
use tower::ServiceExt;

async fn pending_grant_callback(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    user_id: &str,
    host: &str,
    ips: &[&str],
) -> db::Callback {
    let purpose_ref = serde_json::json!({ "host": host, "ips": ips }).to_string();
    db::create_callback(
        pool,
        db::NewCallback {
            target_user: Some(user_id),
            question: Some(&format!("Allow this agent to send requests to {host}?")),
            options: Some(&["Approve".to_string(), "Deny".to_string()]),
            purpose: Some("private_host_grant"),
            purpose_ref: Some(&purpose_ref),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent_id.to_string()), None, 300)
        },
    )
    .await
    .unwrap()
}

async fn answer(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    callback_id: &str,
    payload: &str,
) {
    let body = serde_json::json!({ "payload": payload, "callback_id": callback_id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{agent_id}/inbox"))
                .header("content-type", "application/json")
                .header("Cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "callback fulfillment should succeed; got {}",
        resp.status()
    );
}

async fn user_id(pool: &sqlx::SqlitePool) -> String {
    db::get_user_by_name(pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id
}

#[tokio::test]
async fn approve_records_the_grant() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let uid = user_id(&pool).await;

    let cb = pending_grant_callback(&pool, &agent.id, &uid, "nas.internal", &["10.1.2.3"]).await;
    answer(&app, &cookie, &agent.id, &cb.id, "Approve").await;

    let grants = db::get_agent_host_grants(&pool, &agent.id).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].host, "nas.internal");
    assert_eq!(grants[0].ip, "10.1.2.3");
}

#[tokio::test]
async fn deny_records_nothing() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let uid = user_id(&pool).await;

    let cb = pending_grant_callback(&pool, &agent.id, &uid, "nas.internal", &["10.1.2.3"]).await;
    answer(&app, &cookie, &agent.id, &cb.id, "Deny").await;

    assert!(db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

/// Defense in depth: the tool refuses to raise these and the guard rejects
/// them ahead of any grant lookup, but the handler must not persist one either.
#[tokio::test]
async fn approve_refuses_a_hard_denied_address() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let uid = user_id(&pool).await;

    let cb = pending_grant_callback(
        &pool,
        &agent.id,
        &uid,
        "evil.internal",
        &["10.1.2.3", "169.254.169.254"],
    )
    .await;
    answer(&app, &cookie, &agent.id, &cb.id, "Approve").await;

    assert!(
        db::get_agent_host_grants(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty(),
        "a payload carrying a metadata address must grant nothing at all"
    );
}

#[tokio::test]
async fn approve_with_no_addresses_records_nothing() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let uid = user_id(&pool).await;

    let cb = pending_grant_callback(&pool, &agent.id, &uid, "nas.internal", &[]).await;
    answer(&app, &cookie, &agent.id, &cb.id, "Approve").await;

    assert!(db::get_agent_host_grants(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}
