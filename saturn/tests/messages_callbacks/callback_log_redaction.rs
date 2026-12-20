//! Pins that `handle_callback_response`'s INFO log redacts credential
//! plaintext in `payload_preview` while non-credential payloads keep it.
//! Tests share one global tracing subscriber, so they serialize on a mutex.

use crate::common::*;
use axum::body::Body;
use axum::http::{Method, Request};
use saturn::db;
use std::sync::{Arc, Mutex, OnceLock};
use tower::ServiceExt;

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
// Only reduces interleaving — per-callback-id filtering (`lines_for_callback`)
// actually isolates tests. tokio (not std) Mutex: held across `.await`.
static SERIAL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn serial_lock() -> &'static tokio::sync::Mutex<()> {
    SERIAL.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Keep only log lines tagged `callback_id=<cb_id>` — the buffer is shared
/// across concurrent tests, so peer tests' lines can land in our window.
fn lines_for_callback(captured: &[u8], cb_id: &str) -> String {
    String::from_utf8_lossy(captured)
        .lines()
        .filter(|line| line.contains(cb_id))
        .collect::<Vec<_>>()
        .join("\n")
}

fn capture() -> Arc<Mutex<Vec<u8>>> {
    CAPTURE
        .get_or_init(|| {
            let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
            let writer = SharedBuf(buf.clone());
            tracing_subscriber::fmt()
                .with_writer(writer)
                .with_max_level(tracing::Level::INFO)
                .with_target(true)
                .with_ansi(false)
                .init();
            buf
        })
        .clone()
}

/// Seed an HTTP integration so `set_integration_credential`'s FK lands.
async fn seed_integration_for_credential(pool: &sqlx::SqlitePool, user_id: &str) -> String {
    let int = db::create_integration(
        pool,
        "http",
        "http",
        "log-redaction-test",
        &serde_json::json!({
            "url": "https://api.example.com/v1",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "header",
            "credential_status": "pending_collection",
            "tool_name": "test_log_redact",
            "tool_description": "for callback log redaction test"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        user_id,
    )
    .await
    .expect("seed integration");
    int.id
}

#[tokio::test]
async fn callback_response_log_redacts_integration_credential_plaintext() {
    let buf = capture();
    let _serial = serial_lock().lock().await;

    let (app, pool, cookie) = test_app_authed().await;
    let user_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = create_test_agent(&pool, "Asker", None).await;
    let integration_id = seed_integration_for_credential(&pool, &user_id).await;

    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            target_user: Some(&user_id),
            question: Some("Please provide the credential value"),
            purpose: Some("integration_credential"),
            purpose_ref: Some(&integration_id),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
        },
    )
    .await
    .expect("create callback");

    let plaintext = "sk-secret-plaintext-9z9z9z-unmistakable";
    let body = serde_json::json!({
        "payload": plaintext,
        "callback_id": cb.id,
    });
    let start = buf.lock().unwrap().len();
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
        "credential callback fulfillment should succeed; got {}",
        resp.status()
    );
    let end = buf.lock().unwrap().len();
    let captured = buf.lock().unwrap()[start..end].to_vec();
    let log = lines_for_callback(&captured, &cb.id);

    assert!(
        log.contains("[credential redacted]"),
        "expected redaction marker in INFO log; got:\n{}",
        log
    );
    assert!(
        !log.contains(plaintext),
        "credential plaintext leaked into INFO log; got:\n{}",
        log
    );
}

#[tokio::test]
async fn callback_response_log_preserves_non_credential_preview() {
    let buf = capture();
    let _serial = serial_lock().lock().await;

    let (app, pool, cookie) = test_app_authed().await;
    let user_id = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = create_test_agent(&pool, "Asker", None).await;

    // No purpose → credential branches skip; log emits the truncated preview.
    let cb = db::create_callback(
        &pool,
        db::NewCallback {
            target_user: Some(&user_id),
            question: Some("Do you want to proceed?"),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent.id.clone()), None, 300)
        },
    )
    .await
    .expect("create callback");

    let plaintext = "yes-unmistakable-non-credential-answer-marker";
    let body = serde_json::json!({
        "payload": plaintext,
        "callback_id": cb.id,
    });
    let start = buf.lock().unwrap().len();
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
        "plain ask_user fulfillment should succeed; got {}",
        resp.status()
    );
    let end = buf.lock().unwrap().len();
    let captured = buf.lock().unwrap()[start..end].to_vec();
    let log = lines_for_callback(&captured, &cb.id);

    assert!(
        log.contains(plaintext),
        "non-credential answer should appear in INFO log preview; got:\n{}",
        log
    );
    assert!(
        !log.contains("[credential redacted]"),
        "non-credential answer should NOT be redacted; got:\n{}",
        log
    );
}
