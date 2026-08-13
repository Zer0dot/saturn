//! The mock exists to satisfy one specific client, so the contract is pinned
//! with that client rather than with assertions about our own bytes. Asserting
//! the emitted JSON is what let a bundled tool-call delta look correct while
//! genai silently kept only the first call.

use std::sync::Arc;

use futures::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use saturn_harness::mock::{router, MockState};
use saturn_harness::script::Script;

async fn client_for(script: &str) -> genai::Client {
    let state = Arc::new(MockState::new(Script::parse(script).unwrap(), None).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });

    let resolver = ServiceTargetResolver::from_resolver_fn(move |mut t: genai::ServiceTarget| {
        t.endpoint = Endpoint::from_owned(base.clone());
        t.auth = AuthData::from_single("mock-key".to_string());
        Ok(t)
    });
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
}

const TWO_CALLS: &str = r#"
[[turn]]
[[turn.tool_calls]]
name = "bash"
arguments = '{"command":"ls"}'
[[turn.tool_calls]]
name = "read_file"
arguments = '{"path":"a.txt"}'
"#;

/// The regression that matters: genai keeps only `delta_tool_calls.first()`
/// on a chunk with no finish_reason, so every parallel call after the first
/// vanished before Saturn ever saw it.
#[tokio::test]
async fn genai_receives_every_parallel_tool_call_when_streaming() {
    let client = client_for(TWO_CALLS).await;
    let req = ChatRequest::new(vec![ChatMessage::user("go")]);
    // Saturn streams with capture on, which is where the dropped calls showed.
    let opts = ChatOptions::default().with_capture_tool_calls(true);
    let mut stream = client
        .exec_chat_stream("gpt-4o-mini", req, Some(&opts))
        .await
        .expect("stream starts")
        .stream;

    let mut names = Vec::new();
    while let Some(event) = stream.next().await {
        match event.expect("stream event") {
            ChatStreamEvent::ToolCallChunk(c) => names.push(c.tool_call.fn_name.clone()),
            ChatStreamEvent::End(end) => {
                let captured: Vec<String> = end
                    .captured_into_tool_calls()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| c.fn_name)
                    .collect();
                assert_eq!(captured, vec!["bash", "read_file"], "captured tool calls");
            }
            _ => {}
        }
    }
    assert_eq!(names, vec!["bash", "read_file"], "streamed tool calls");
}

#[tokio::test]
async fn genai_reads_streamed_text() {
    let client = client_for("[[turn]]\ntext = \"hello from the mock\"").await;
    let req = ChatRequest::new(vec![ChatMessage::user("hi")]);
    let mut stream = client
        .exec_chat_stream("gpt-4o-mini", req, None)
        .await
        .expect("stream starts")
        .stream;

    let mut text = String::new();
    while let Some(event) = stream.next().await {
        if let ChatStreamEvent::Chunk(c) = event.expect("stream event") {
            text.push_str(&c.content);
        }
    }
    assert_eq!(text, "hello from the mock");
}

#[tokio::test]
async fn genai_reads_a_non_streaming_reply_with_tool_calls() {
    let client = client_for(TWO_CALLS).await;
    let req = ChatRequest::new(vec![ChatMessage::user("go")]);
    let resp = client
        .exec_chat("gpt-4o-mini", req, None)
        .await
        .expect("chat completes");
    let names: Vec<String> = resp
        .into_tool_calls()
        .into_iter()
        .map(|c| c.fn_name)
        .collect();
    assert_eq!(names, vec!["bash", "read_file"]);
}
