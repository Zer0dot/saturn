//! Wire-shape lock: the compaction summarizer must be a streaming call.
//! Subscription backends (ChatGPT/Codex) reject `stream: false` outright, so
//! a non-streaming summarizer breaks compaction for every agent on one.

mod common;

use common::{create_test_agent, test_pool};
use saturn::events::SystemEvent;
use std::io::{Read, Write};
use std::sync::mpsc;
use tokio::sync::broadcast;

/// Fake provider that records the request body and replies with a minimal
/// OpenAI-style SSE stream carrying one text delta.
fn spawn_capturing_provider() -> (String, mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        sock.set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .ok();
        let mut buf = [0u8; 65536];
        let mut seen = Vec::new();
        // Read past end-of-headers, then the declared body length.
        loop {
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
            let text = String::from_utf8_lossy(&seen);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .or_else(|| {
                        head.lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                    })
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if body.len() >= len {
                    let _ = tx.send(body.to_string());
                    break;
                }
            }
        }
        // Responses-API SSE, the shape the ChatGPT backend actually sends.
        let sse = "event: response.output_text.delta\n\
                   data: {\"type\":\"response.output_text.delta\",\"delta\":\"summary text\"}\n\n\
                   event: response.completed\n\
                   data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
             content-length: {}\r\nconnection: close\r\n\r\n{sse}",
            sse.len()
        );
        sock.write_all(response.as_bytes()).ok();
        let _ = sock.shutdown(std::net::Shutdown::Write);
        while let Ok(n) = sock.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
    });
    (format!("http://127.0.0.1:{port}/"), rx)
}

fn client_for(base_url: String) -> genai::Client {
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut t: genai::ServiceTarget| {
            t.endpoint = genai::resolver::Endpoint::from_owned(base_url.clone());
            t.auth = genai::resolver::AuthData::from_single("test-key".to_string());
            Ok(t)
        },
    );
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
}

/// Only the Responses wire protocol needs the streaming transport; forcing
/// it everywhere would change the wire for providers this feature never
/// touches, and their buffered path carries its own truncation guards.
#[test]
fn only_the_responses_protocol_takes_the_streaming_path() {
    assert!(saturn::context::requires_streaming("openai_resp::gpt-5.5"));
    assert!(!saturn::context::requires_streaming("claude-opus-4-8"));
    assert!(!saturn::context::requires_streaming("openai::gpt-4o"));
}

#[tokio::test]
async fn compaction_summarizer_requests_a_stream() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Worker", None).await;

    for i in 0..60 {
        let text = "lorem ipsum dolor sit amet ".repeat(40);
        let msg = if i % 2 == 0 {
            genai::chat::ChatMessage::user(text)
        } else {
            genai::chat::ChatMessage::assistant(text)
        };
        saturn::db::append_history_message(&pool, &agent.id, &msg, None, None)
            .await
            .unwrap();
    }
    let (base_url, requests) = spawn_capturing_provider();
    let (events, _rx) = broadcast::channel::<SystemEvent>(64);

    let archive = tempfile::tempdir().unwrap();
    let compacted = saturn::context::compact_history_in_workspace(
        &pool,
        &agent.id,
        "openai_resp::gpt-5.5",
        &client_for(base_url),
        &events,
        200,
        &genai::chat::ChatOptions::default(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect("compaction must succeed against a streaming provider");

    let body = requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("compaction must reach the provider");
    let json: serde_json::Value = serde_json::from_str(&body).expect("request body is JSON");
    assert_eq!(
        json["stream"], true,
        "a non-streaming summarizer is rejected outright by subscription backends"
    );

    // The stream must also be *captured*: without capture the summary comes
    // back empty and compaction fails for every provider, not just Codex.
    let summary = compacted
        .iter()
        .find_map(|m| {
            m.content.parts().iter().find_map(|p| match p {
                genai::chat::ContentPart::Text(t) if t.contains("summary text") => Some(t.clone()),
                _ => None,
            })
        })
        .expect("the streamed summary must land in the rewritten history");
    assert!(summary.contains("summary text"));
}
