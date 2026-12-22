//! Pins that `handle_callback_response`'s INFO log redacts credential
//! plaintext in `payload_preview` while non-credential payloads keep it.
//! The binary has one global tracing subscriber; captures filter by callback id.

use crate::common::{create_test_agent, Api};
use crate::support::user_id;
use saturn::db::{self, MessageSender};
use serde_json::json;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
    type Writer = SharedBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

static CAPTURE: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

fn capture() -> Arc<Mutex<Vec<u8>>> {
    CAPTURE
        .get_or_init(|| {
            let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
            tracing_subscriber::fmt()
                .with_writer(SharedBuf(buf.clone()))
                .with_max_level(tracing::Level::INFO)
                .with_target(true)
                .with_ansi(false)
                .init();
            buf
        })
        .clone()
}

/// Log lines tagged with `cb_id` written since byte `start` of the shared
/// buffer; concurrent tests' lines can land in the same window.
fn lines_for_callback(buf: &Mutex<Vec<u8>>, start: usize, cb_id: &str) -> String {
    let captured = buf.lock().unwrap()[start..].to_vec();
    String::from_utf8_lossy(&captured)
        .lines()
        .filter(|line| line.contains(cb_id))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn callback_response_log_redacts_only_credential_answers() {
    let buf = capture();
    for (purpose, question, plaintext) in [
        (
            Some("integration_credential"),
            "Please provide the credential value",
            "sk-secret-plaintext-9z9z9z-unmistakable",
        ),
        (
            None,
            "Do you want to proceed?",
            "yes-unmistakable-non-credential-answer-marker",
        ),
    ] {
        let credential = purpose.is_some();
        let (api, pool) = Api::authed().await;
        let user_id = user_id(&pool, "test_user").await;
        let agent = create_test_agent(&pool, "Asker", None).await;
        let config = json!({
            "url": "https://api.example.com/v1",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "header",
            "credential_status": "pending_collection",
            "tool_name": "test_log_redact",
            "tool_description": "for callback log redaction test"
        });
        // The integration lets `set_integration_credential`'s FK land.
        let integration = db::create_integration(
            &pool,
            "http",
            "http",
            "log-redaction-test",
            &config.to_string(),
            true,
            "self_only",
            "user",
            &user_id,
        )
        .await
        .unwrap();
        let asker = MessageSender::Agent(agent.id.clone());
        let ask = db::NewCallback {
            target_user: Some(&user_id),
            question: Some(question),
            purpose,
            purpose_ref: purpose.map(|_| integration.id.as_str()),
            ..db::NewCallback::new(&asker, None, 300)
        };
        let cb = db::create_callback(&pool, ask).await.unwrap();

        let start = buf.lock().unwrap().len();
        let uri = format!("/api/v1/agents/{}/inbox", agent.id);
        let reply = api
            .post(&uri, json!({ "payload": plaintext, "callback_id": cb.id }))
            .await;
        assert!(reply.status.is_success(), "{question}: {}", reply.text);
        let log = lines_for_callback(&buf, start, &cb.id);

        assert_eq!(
            log.contains("[credential redacted]"),
            credential,
            "{question}: redaction marker; got:\n{log}"
        );
        assert_eq!(
            log.contains(plaintext),
            !credential,
            "{question}: plaintext in preview; got:\n{log}"
        );
    }
}
