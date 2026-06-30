//! Real-handler lock: answering a `watcher_credential` callback through the API
//! must append a `credential_refs` entry carrying the new credential's stable
//! id (`source_credential_id`), not just its name. The hand-simulated test in
//! `tools_watcher_crud.rs` mimics the SQL; this drives the actual
//! `handle_callback_response`, so a regression in `messages.rs` (dropping the
//! id from the appended ref) is caught here.

use crate::common::{create_test_agent, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request};
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use tower::ServiceExt;

#[tokio::test]
async fn watcher_credential_callback_persists_source_credential_id() {
    let (app, pool, cookie) = test_app_authed().await;
    let user_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = create_test_agent(&pool, "Asker", None).await;

    // A watcher with empty credential_refs (the pre-answer shape).
    let cfg = serde_json::json!({
        "poll_command": "true",
        "interval_seconds": 60,
        "on_fire_message": "x",
        "timeout_seconds": 60,
        "enabled": true,
        "credential_refs": []
    });
    let watcher = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "telegram-watcher",
        &cfg.to_string(),
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();

    // Pending watcher_credential callback. The env var name lives between the
    // first backtick pair (what `extract_mcp_env_var_name` parses).
    let cb = db::create_callback(
        &pool,
        &db::MessageSender::Agent(agent.id.clone()),
        None,
        300,
        Some(&user_id),
        Some("Provide the value for `TELEGRAM_BOT_TOKEN`"),
        None,
        None,
        Some("watcher_credential"),
        Some(&watcher.id),
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "the-token", "callback_id": cb.id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "watcher_credential callback fulfillment should succeed; got {}",
        resp.status()
    );

    // The real handler must have appended a ref carrying the credential id.
    let loaded = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    let parsed: WatcherConfig = serde_json::from_value(loaded.config).unwrap();
    assert_eq!(
        parsed.credential_refs.len(),
        1,
        "handler appends exactly one ref"
    );
    let r = &parsed.credential_refs[0];
    assert_eq!(r.name, "TELEGRAM_BOT_TOKEN");
    assert!(
        r.source_credential_id.is_some(),
        "real handler must persist source_credential_id, not just the name"
    );
    let stored =
        db::get_credential_id_by_name(&pool, &format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id))
            .await
            .unwrap();
    assert_eq!(
        r.source_credential_id, stored,
        "persisted ref id must match the actually-stored credential"
    );
}
