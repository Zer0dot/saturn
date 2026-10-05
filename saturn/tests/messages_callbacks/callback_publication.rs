use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use saturn::{db, dispatcher::ping::build_ping_payload};
use tower::ServiceExt;

#[tokio::test]
async fn slow_credential_hook_suppresses_reminders_then_preserves_redaction_and_backstop() {
    let dir = tempfile::tempdir().unwrap();
    let reached = dir.path().join("reached");
    let release = dir.path().join("release");
    let script = format!(
        r#"
import sys,json,time,pathlib
for line in sys.stdin:
 r=json.loads(line)
 if r.get('method')=='initialize':
  pathlib.Path({reached:?}).touch()
  while not pathlib.Path({release:?}).exists(): time.sleep(.01)
  result={{'protocolVersion':r['params']['protocolVersion'],'capabilities':{{'tools':{{}}}},'serverInfo':{{'name':'isolated','version':'1'}}}}
 elif r.get('method')=='tools/list': result={{'tools':[]}}
 else: continue
 print(json.dumps({{'jsonrpc':'2.0','id':r['id'],'result':result}}),flush=True)
"#,
        reached = reached.to_string_lossy(),
        release = release.to_string_lossy()
    );
    let config = crate::common::test_config();
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = crate::common::make_test_cookie(&app, "publication-user")
        .await
        .unwrap();
    let parent = crate::common::create_test_agent(&state.pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&state.pool, "recipient", None).await;
    let inbound = db::create_callback(
        &state.pool,
        &db::MessageSender::Agent(parent.id),
        Some(&recipient.id),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let integration = db::create_integration(
        &state.pool,
        "mcp",
        "mcp",
        "isolated",
        &serde_json::json!({"command":"python3","args":["-c",script]}).to_string(),
        true,
        "self_only",
        "agent",
        &recipient.id,
    )
    .await
    .unwrap();
    let question = db::create_callback(
        &state.pool,
        &db::MessageSender::Agent(recipient.id.clone()),
        None,
        1,
        None,
        Some("Provide `SYNTHETIC_KEY`"),
        None,
        None,
        Some("mcp_credential"),
        Some(&integration.id),
    )
    .await
    .unwrap();
    let uri = format!("/api/v1/agents/{}/inbox", recipient.id);
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("Cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({"callback_id":question.id,"payload":"synthetic-test-only-value"})
                .to_string(),
        ))
        .unwrap();
    let handler = tokio::spawn(app.oneshot(request));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !reached.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        db::get_callback(&state.pool, &question.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Fulfilled
    );
    for _ in 0..3 {
        assert!(!db::list_agents_needing_callback_ping(&state.pool, 1)
            .await
            .unwrap()
            .iter()
            .any(|agent| agent.id == recipient.id));
        assert!(
            db::enqueue_callback_ping(&state.pool, &recipient.id, 1, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db::claim_idle_agent_messages(&state.pool, &recipient.id, build_ping_payload)
                .await
                .unwrap()
                .is_none()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    std::fs::write(release, "release").unwrap();
    let response = handler.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let message = crate::common::body_json(response).await;
    let payload = message["payload"].as_str().unwrap();
    assert!(payload.contains(db::CredentialPurpose::Mcp.agent_history_hint()));
    assert!(!payload.contains("synthetic-test-only-value"));
    db::mark_message_processed(&state.pool, message["id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(
        db::enqueue_callback_ping(&state.pool, &recipient.id, 1, build_ping_payload)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        db::get_callback(&state.pool, &inbound.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
    state.mcp.deregister(&integration.id).await;
}

#[tokio::test]
async fn credential_hook_error_releases_admission_guard_without_retrying() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let parent = crate::common::create_test_agent(&pool, "parent", None).await;
    let recipient = crate::common::create_test_agent(&pool, "recipient", None).await;
    db::create_callback(
        &pool,
        &db::MessageSender::Agent(parent.id),
        Some(&recipient.id),
        1,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let question = db::create_callback(
        &pool,
        &db::MessageSender::Agent(recipient.id.clone()),
        None,
        1,
        None,
        Some("Provide credential"),
        None,
        None,
        Some("integration_credential"),
        Some("missing-integration"),
    )
    .await
    .unwrap();
    let response = app.oneshot(Request::builder().method(Method::POST).uri(format!("/api/v1/agents/{}/inbox", recipient.id)).header("Cookie", cookie).header("content-type", "application/json").body(Body::from(serde_json::json!({"callback_id":question.id,"payload":"synthetic-test-only-value"}).to_string())).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        db::enqueue_callback_ping(&pool, &recipient.id, 1, build_ping_payload)
            .await
            .unwrap()
            .is_some()
    );
}
