//! A credential answer's hook runs after the callback is fulfilled: reminders
//! stay suppressed while it runs, the delivered payload is redacted, and the
//! backstop reminder for other obligations returns once it finishes.

use crate::common::{
    callback_row, create_test_agent, test_app_with_config_and_state, test_config, wait_until, Api,
    WAIT_DEADLINE,
};
use crate::support::{credential_ask, integration};
use axum::http::StatusCode;
use saturn::db::{self, CallbackStatus, MessageSender};
use saturn::dispatcher::ping::build_ping_payload;
use serde_json::json;
use sqlx::SqlitePool;

async fn ping(pool: &SqlitePool, agent_id: &str) -> Option<db::Message> {
    db::enqueue_callback_ping(pool, agent_id, 1, build_ping_payload)
        .await
        .unwrap()
}

/// `asker` waits on `recipient`, who asks anyone for a `purpose` credential.
async fn inbound_and_credential_ask(
    pool: &SqlitePool,
    asker: &str,
    recipient: &str,
    question: &str,
    purpose: (&str, &str),
) -> (db::Callback, db::Callback) {
    let parent = MessageSender::Agent(asker.to_string());
    let inbound = db::NewCallback::new(&parent, Some(recipient), 1);
    let inbound = db::create_callback(pool, inbound).await.unwrap();
    let (purpose, purpose_ref) = (Some(purpose.0), Some(purpose.1));
    let ask = credential_ask(pool, recipient, None, question, purpose, purpose_ref).await;
    (inbound, ask)
}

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
    let (app, state) = test_app_with_config_and_state(test_config()).await;
    let api = Api::login(&app, "publication-user").await;
    let pool = &state.pool;
    let parent = create_test_agent(pool, "parent", None).await;
    let recipient = create_test_agent(pool, "recipient", None).await;
    let config = json!({"command": "python3", "args": ["-c", script]});
    let integration = integration(pool, "mcp", "isolated", &config, &recipient.id).await;
    let purpose = ("mcp_credential", integration.id.as_str());
    let question = "Provide `SYNTHETIC_KEY`";
    let (inbound, ask) =
        inbound_and_credential_ask(pool, &parent.id, &recipient.id, question, purpose).await;

    let uri = format!("/api/v1/agents/{}/inbox", recipient.id);
    let body = json!({"callback_id": ask.id, "payload": "synthetic-test-only-value"});
    let handler = tokio::spawn(async move { api.post(&uri, body).await });
    wait_until("credential hook starts", WAIT_DEADLINE, || async {
        reached.exists()
    })
    .await;

    assert_eq!(
        callback_row(pool, &ask.id).await.status,
        CallbackStatus::Fulfilled
    );
    for _ in 0..3 {
        let listed = db::list_agents_needing_callback_ping(pool, 1)
            .await
            .unwrap();
        assert!(!listed.iter().any(|agent| agent.id == recipient.id));
        assert!(ping(pool, &recipient.id).await.is_none());
        let claim = db::claim_idle_agent_messages(pool, &recipient.id, build_ping_payload)
            .await
            .unwrap();
        assert!(claim.is_none());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    std::fs::write(release, "release").unwrap();
    let message = handler.await.unwrap().is(StatusCode::CREATED);
    let payload = message["payload"].as_str().unwrap();
    assert!(payload.contains(db::CredentialPurpose::Mcp.agent_history_hint()));
    assert!(!payload.contains("synthetic-test-only-value"));
    db::mark_message_processed(pool, message["id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(ping(pool, &recipient.id).await.is_some());
    assert_eq!(
        callback_row(pool, &inbound.id).await.status,
        CallbackStatus::Pending
    );
    state.mcp.deregister(&integration.id).await;
}

#[tokio::test]
async fn credential_hook_error_releases_admission_guard_without_retrying() {
    let (api, pool) = Api::authed().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let recipient = create_test_agent(&pool, "recipient", None).await;
    let purpose = ("integration_credential", "missing-integration");
    let question = "Provide credential";
    let (_, ask) =
        inbound_and_credential_ask(&pool, &parent.id, &recipient.id, question, purpose).await;

    let uri = format!("/api/v1/agents/{}/inbox", recipient.id);
    let body = json!({"callback_id": ask.id, "payload": "synthetic-test-only-value"});
    api.post(&uri, body)
        .await
        .is(StatusCode::INTERNAL_SERVER_ERROR);

    assert!(ping(&pool, &recipient.id).await.is_some());
}
