//! Wire-shape lock: the compaction summarizer must be a streaming call.
//! Subscription backends (ChatGPT/Codex) reject `stream: false` outright, so
//! a non-streaming summarizer breaks compaction for every agent on one.

mod common;

use common::{create_test_agent, llm_client, llm_requests, mock_llm, sse_events, test_pool};
use genai::chat::{ChatMessage, ChatOptions, ContentPart};
use saturn::events::EventBus;
use serde_json::json;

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
            ChatMessage::user(text)
        } else {
            ChatMessage::assistant(text)
        };
        saturn::db::append_history_message(&pool, &agent.id, &msg, None, None)
            .await
            .unwrap();
    }
    // Responses-API SSE, the shape the ChatGPT backend actually sends.
    let provider = mock_llm(vec![sse_events(&[
        json!({"type": "response.output_text.delta", "delta": "summary text"}),
        json!({"type": "response.completed",
            "response": {"id": "r1", "status": "completed", "output": []}}),
    ])])
    .await;
    let (events, _rx) = EventBus::channel(64);

    let archive = tempfile::tempdir().unwrap();
    let compacted = saturn::context::compact_history_in_workspace(
        &pool,
        &agent.id,
        "openai_resp::gpt-5.5",
        &llm_client(&format!("{}/", provider.uri())),
        &events,
        200,
        &ChatOptions::default(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect("compaction must succeed against a streaming provider");

    let requests = llm_requests(&provider).await;
    assert_eq!(
        requests[0]["stream"], true,
        "a non-streaming summarizer is rejected outright by subscription backends"
    );

    // Without capture the summary comes back empty and compaction fails for
    // every provider, not just Codex.
    let captured = compacted.iter().any(|m| {
        m.content
            .parts()
            .iter()
            .any(|p| matches!(p, ContentPart::Text(t) if t.contains("summary text")))
    });
    assert!(
        captured,
        "the streamed summary must land in the rewritten history"
    );
}
