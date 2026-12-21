//! Scripted mock LLM providers: SSE bodies per wire dialect, an in-order
//! responder, and a genai client pointed at the mock.

use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::ServiceTarget;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

/// genai client sending every provider call to `endpoint` (trailing `/` kept).
pub fn llm_client(endpoint: &str) -> genai::Client {
    let endpoint = endpoint.to_string();
    let resolver = ServiceTargetResolver::from_resolver_fn(move |mut target: ServiceTarget| {
        target.endpoint = Endpoint::from_owned(endpoint.clone());
        target.auth = AuthData::from_single("test-key");
        Ok(target)
    });
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
}

/// One `event: <type>` + `data:` frame per event: the Anthropic and OpenAI
/// Responses stream shape.
pub fn sse_events(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

/// Anthropic stream of `blocks`. `text` and `thinking` blocks stream their
/// text (`thinking` also its `signature`, when present); `tool_use` streams
/// `input`, verbatim when it is a string; other blocks start as given.
/// `stop: None` is `tool_use` when any block is a tool call, else `end_turn`.
pub fn anthropic_sse(blocks: &[Value], stop: Option<&str>) -> String {
    let mut events = vec![json!({"type":"message_start", "message":{"id":"fixture",
        "type":"message", "role":"assistant", "model":"fixture", "content":[],
        "usage":{"input_tokens":3, "output_tokens":0}}})];
    for (index, block) in blocks.iter().enumerate() {
        let kind = block["type"].as_str().unwrap();
        let (start, mut deltas) = match kind {
            "text" => (
                json!({"type":"text", "text":""}),
                vec![json!({"type":"text_delta", "text":block["text"]})],
            ),
            "thinking" => (
                json!({"type":"thinking", "thinking":""}),
                vec![json!({"type":"thinking_delta", "thinking":block["thinking"]})],
            ),
            "tool_use" => {
                let input = &block["input"];
                let partial = input
                    .as_str()
                    .map_or_else(|| input.to_string(), str::to_owned);
                (
                    json!({"type":"tool_use", "id":block["id"], "name":block["name"], "input":{}}),
                    vec![json!({"type":"input_json_delta", "partial_json":partial})],
                )
            }
            _ => (block.clone(), vec![]),
        };
        if kind == "thinking" && block["signature"].is_string() {
            deltas.push(json!({"type":"signature_delta", "signature":block["signature"]}));
        }
        events.push(json!({"type":"content_block_start", "index":index, "content_block":start}));
        for delta in deltas {
            events.push(json!({"type":"content_block_delta", "index":index, "delta":delta}));
        }
        events.push(json!({"type":"content_block_stop", "index":index}));
    }
    let calls_tool = blocks.iter().any(|block| block["type"] == "tool_use");
    let stop = stop.unwrap_or(if calls_tool { "tool_use" } else { "end_turn" });
    events.push(json!({"type":"message_delta", "delta":{"stop_reason":stop},
        "usage":{"output_tokens":5}}));
    events.push(json!({"type":"message_stop"}));
    sse_events(&events)
}

/// OpenAI chat-completions stream: `text` (if any), then `calls`, then the
/// finish reason (`tool_calls` when there are calls, else `stop`).
pub fn openai_chat_sse(text: &str, calls: &[Value]) -> String {
    let chunk = |delta: Value, finish: Option<&str>| json!({"choices":[{"index":0, "delta":delta, "finish_reason":finish}]});
    let mut chunks = Vec::new();
    if !text.is_empty() {
        chunks.push(chunk(json!({"content":text}), None));
    }
    if !calls.is_empty() {
        chunks.push(chunk(json!({"tool_calls":calls}), None));
    }
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    chunks.push(chunk(json!({}), Some(finish)));
    let frames: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
    frames + "data: [DONE]\n\n"
}

/// One streamed OpenAI chat tool call for [`openai_chat_sse`].
pub fn openai_tool_call(index: usize, id: &str, name: &str, args: Value) -> Value {
    json!({"index":index, "id":id, "type":"function",
        "function":{"name":name, "arguments":args.to_string()}})
}

/// Serves SSE `bodies` in request order; a request past the script panics
/// unless built with [`InOrder::repeat_last`].
#[derive(Clone)]
pub struct InOrder {
    bodies: Arc<Vec<String>>,
    next: Arc<AtomicUsize>,
    repeat_last: bool,
}

impl InOrder {
    pub fn new(bodies: Vec<String>) -> Self {
        assert!(!bodies.is_empty(), "script at least one response");
        Self {
            bodies: Arc::new(bodies),
            next: Arc::default(),
            repeat_last: false,
        }
    }

    /// Lenient script: once exhausted, every request gets the last body.
    pub fn repeat_last(bodies: Vec<String>) -> Self {
        Self {
            repeat_last: true,
            ..Self::new(bodies)
        }
    }
}

impl Respond for InOrder {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let index = self.next.fetch_add(1, Ordering::SeqCst);
        let body = match self.bodies.get(index) {
            Some(body) => body,
            None if self.repeat_last => self.bodies.last().unwrap(),
            None => panic!("unscripted provider request #{}", index + 1),
        };
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body.clone())
    }
}

/// Mock provider answering POSTs from `bodies` via [`InOrder`]; dropping it
/// fails the test unless exactly `bodies.len()` requests arrived.
pub async fn mock_llm(bodies: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    let expected = bodies.len() as u64;
    Mock::given(method("POST"))
        .respond_with(InOrder::new(bodies))
        .expect(expected)
        .mount(&server)
        .await;
    server
}

/// JSON bodies of every request `server` received, in arrival order.
pub async fn llm_requests(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect()
}
