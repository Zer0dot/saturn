//! The mock exists to satisfy one specific client, so the contract is pinned
//! with that client rather than with assertions about our own bytes. Asserting
//! the emitted JSON is what let a bundled tool-call delta look correct while
//! genai silently kept only the first call.

use std::sync::Arc;

use futures::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use saturn_harness::mock::{router, MockState, Pace};
use saturn_harness::script::Script;

/// The contract is only worth anything if it tests the client that ships,
/// and nothing else makes the two pins move together.
#[test]
fn the_genai_pin_matches_the_runtime() {
    let pin_in = |path: &str, section: &str| -> Option<toml::Value> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        let src = std::fs::read_to_string(&p).ok()?;
        let manifest: toml::Value = toml::from_str(&src).expect("valid Cargo manifest");
        Some(manifest[section]["genai"].clone())
    };
    let ours = pin_in("Cargo.toml", "dev-dependencies").expect("our own Cargo.toml");
    // The runtime manifest is absent from the split-out harness repository.
    if let Some(runtime) = pin_in("../saturn/Cargo.toml", "dependencies") {
        assert_eq!(
            ours, runtime,
            "harness genai pin must match the runtime's, or this file tests a client nobody ships"
        );
    }
    let exact_version = ours
        .as_str()
        .is_some_and(|version| version.starts_with('='));
    let exact_revision = ours.get("git").and_then(toml::Value::as_str).is_some()
        && ours
            .get("rev")
            .and_then(toml::Value::as_str)
            .is_some_and(|rev| rev.len() == 40 && rev.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(
        exact_version || exact_revision,
        "genai must be exact-pinned, got {ours:?}"
    );
}

async fn client_for(script: &str) -> genai::Client {
    client_paced(script, Pace::default()).await
}

async fn client_paced(script: &str, pace: Pace) -> genai::Client {
    let mut state = MockState::new(Script::parse(script).unwrap(), None).unwrap();
    state.pace = pace;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(Arc::new(state))).await });

    let resolver = ServiceTargetResolver::from_resolver_fn(move |mut t: genai::ServiceTarget| {
        t.endpoint = Endpoint::from_owned(base.clone());
        t.auth = AuthData::from_single("mock-key".to_string());
        Ok(t)
    });
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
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
async fn genai_reads_streamed_text_whole_or_paced() {
    let paced = Pace {
        ttfb: std::time::Duration::from_millis(5),
        per_frame: std::time::Duration::from_millis(2),
        delta_tokens: Some(1),
    };
    for (pace, expected) in [
        (Pace::default(), vec!["hello from the mock"]),
        (paced, vec!["hello ", "from ", "the ", "mock"]),
    ] {
        let client = client_paced("[[turn]]\ntext = \"hello from the mock\"", pace).await;
        let req = ChatRequest::new(vec![ChatMessage::user("hi")]);
        let mut stream = client
            .exec_chat_stream("gpt-4o-mini", req, None)
            .await
            .expect("stream starts")
            .stream;

        let mut chunks = Vec::new();
        while let Some(event) = stream.next().await {
            if let ChatStreamEvent::Chunk(c) = event.expect("stream event") {
                chunks.push(c.content);
            }
        }
        assert_eq!(chunks, expected, "{pace:?}");
    }
}

/// Digit-free, so a status can only be observed structurally: matching on
/// the rendered message would be satisfied by the mock's own echoed body.
const NO_DIGITS: &str = r#"{"error":{"message":"scripted failure"}}"#;

/// Structural, mirroring `saturn/src/executor/llm_retry.rs`: the status is
/// recovered from `webc::Error::ResponseFailedStatus`, not from a string.
fn oneshot_status(err: &genai::Error) -> Option<u16> {
    match err {
        genai::Error::WebModelCall { webc_error, .. }
        | genai::Error::WebAdapterCall { webc_error, .. } => match webc_error {
            genai::webc::Error::ResponseFailedStatus { status, .. } => Some(status.as_u16()),
            _ => None,
        },
        _ => None,
    }
}

/// Saturn downcasts a boxed `genai::Error` out of the stream item to reach
/// `HttpError`. Flatten that box and every scripted status silently
/// reclassifies, so the shape — not the text — is what must be pinned.
fn stream_status(err: &genai::Error) -> Option<u16> {
    match err {
        genai::Error::HttpError { status, .. } => Some(status.as_u16()),
        genai::Error::WebStream { error, .. } => match error.downcast_ref::<genai::Error>() {
            Some(inner) => stream_status(inner),
            None => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn genai_surfaces_a_scripted_status_on_the_streaming_path() {
    for want in [400u16, 429, 503] {
        let script = format!("[[turn]]\nstatus = {want}\nbody = '{NO_DIGITS}'\nrepeat = true");
        let client = client_for(&script).await;
        let req = ChatRequest::new(vec![ChatMessage::user("go")]);
        let opts = ChatOptions::default().with_capture_tool_calls(true);

        // The failure may surface at connect or as the first stream item.
        let err = match client
            .exec_chat_stream("gpt-4o-mini", req, Some(&opts))
            .await
        {
            Err(e) => e,
            Ok(started) => {
                let mut stream = started.stream;
                let mut found = None;
                while let Some(event) = stream.next().await {
                    if let Err(e) = event {
                        found = Some(e);
                        break;
                    }
                }
                found.unwrap_or_else(|| panic!("status {want} never surfaced as an error"))
            }
        };
        assert_eq!(
            stream_status(&err),
            Some(want),
            "status not recoverable from the error shape: {err:?}"
        );
    }
}

#[tokio::test]
async fn genai_surfaces_a_scripted_status_on_the_one_shot_path() {
    let script = format!("[[turn]]\nstatus = 429\nbody = '{NO_DIGITS}'\nrepeat = true");
    let client = client_for(&script).await;
    let req = ChatRequest::new(vec![ChatMessage::user("go")]);
    let err = client
        .exec_chat("gpt-4o-mini", req, None)
        .await
        .expect_err("a scripted 429 must not read as success");
    assert_eq!(oneshot_status(&err), Some(429), "got {err:?}");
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
