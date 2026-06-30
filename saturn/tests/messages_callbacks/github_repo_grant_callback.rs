//! Real-handler lock: answering a `github_repo_grant` callback through the API
//! must add the repo to the asking agent's per-agent extras on "Approve", and
//! do nothing on "Deny". Drives the actual `handle_callback_response` →
//! `github_grant::handle_github_repo_grant` path, so a regression in the
//! dispatch wiring is caught here.

use crate::common::{create_test_agent, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request};
use saturn::db;
use tower::ServiceExt;

async fn pending_grant_callback(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    user_id: &str,
    repo_id: i64,
    full_name: &str,
) -> db::Callback {
    let purpose_ref = serde_json::json!({ "repo_id": repo_id, "full_name": full_name }).to_string();
    db::create_callback(
        pool,
        &db::MessageSender::Agent(agent_id.to_string()),
        None,
        300,
        Some(user_id),
        Some(&format!(
            "Grant write access to {full_name} for this agent?"
        )),
        Some(&["Approve".to_string(), "Deny".to_string()]),
        None,
        Some("github_repo_grant"),
        Some(&purpose_ref),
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

#[tokio::test]
async fn approve_grants_repo_to_agent() {
    let (app, pool, cookie) = test_app_authed().await;
    let user_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let cb = pending_grant_callback(&pool, &agent.id, &user_id, 555, "acme/backend").await;
    answer(&app, &cookie, &agent.id, &cb.id, "Approve").await;

    let extras = db::get_agent_repo_extras(&pool, &agent.id).await.unwrap();
    assert_eq!(extras.len(), 1, "approve must record exactly one extra");
    assert_eq!(extras[0].id, 555);
    assert_eq!(extras[0].full_name, "acme/backend");
}

#[tokio::test]
async fn deny_grants_nothing() {
    let (app, pool, cookie) = test_app_authed().await;
    let user_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = create_test_agent(&pool, "Asker", None).await;

    let cb = pending_grant_callback(&pool, &agent.id, &user_id, 555, "acme/backend").await;
    answer(&app, &cookie, &agent.id, &cb.id, "Deny").await;

    assert!(
        db::get_agent_repo_extras(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty(),
        "deny must not grant any repo"
    );
}
