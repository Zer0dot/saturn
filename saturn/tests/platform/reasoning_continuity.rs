use genai::chat::ChatMessage;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

const MODEL: &str = "claude-opus-4-8";

fn event(value: Value) -> String {
    format!(
        "event: {}\ndata: {value}\n\n",
        value["type"].as_str().unwrap()
    )
}

pub(super) fn anthropic(blocks: &[Value]) -> String {
    let mut s = event(
        json!({"type":"message_start", "message":{"id":"fixture", "type":"message",
        "role":"assistant", "model":MODEL, "content":[], "usage":{"input_tokens":3,"output_tokens":0}}}),
    );
    for (index, block) in blocks.iter().enumerate() {
        let typ = block["type"].as_str().unwrap();
        let start = match typ {
            "thinking" => json!({"type":typ,"thinking":""}),
            "text" => json!({"type":typ,"text":""}),
            "tool_use" => json!({"type":typ,"id":block["id"],"name":block["name"],"input":{}}),
            _ => block.clone(),
        };
        s += &event(json!({"type":"content_block_start","index":index,"content_block":start}));
        let deltas = match typ {
            "thinking" => vec![
                json!({"type":"thinking_delta","thinking":block["thinking"]}),
                json!({"type":"signature_delta","signature":block["signature"]}),
            ],
            "text" => vec![json!({"type":"text_delta","text":block["text"]})],
            "tool_use" => {
                vec![json!({"type":"input_json_delta","partial_json":block["input"].to_string()})]
            }
            _ => vec![],
        };
        for delta in deltas {
            s += &event(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        s += &event(json!({"type":"content_block_stop","index":index}));
    }
    let stop = if blocks.iter().any(|b| b["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    s += &event(
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":5}}),
    );
    s += &event(json!({"type":"message_stop"}));
    s
}

fn signed(text: &str, signature: &str) -> Value {
    json!({"type":"thinking","thinking":text,"signature":signature})
}

fn redacted(data: &str) -> Value {
    json!({"type":"redacted_thinking","data":data})
}

fn tool(id: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":"search_agents","input":{"query":"continuity"}})
}

#[derive(Clone)]
struct Script {
    responses: Vec<String>,
    next: Arc<AtomicUsize>,
}

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let index = self.next.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(
                self.responses
                    .get(index)
                    .expect("unexpected provider request"),
            )
    }
}

async fn server(responses: Vec<String>) -> MockServer {
    let server = MockServer::start().await;
    let count = responses.len() as u64;
    Mock::given(method("POST"))
        .respond_with(Script {
            responses,
            next: Arc::new(AtomicUsize::new(0)),
        })
        .expect(count)
        .mount(&server)
        .await;
    server
}

async fn execute(ctx: &saturn::executor::ExecutorContext, agent: &saturn::db::Agent) {
    crate::common::create_test_message(&ctx.pool, &agent.id, "continue fixture").await;
    let (_tx, rx) = tokio::sync::watch::channel(None);
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        ctx.execute(agent.clone(), rx),
    )
    .await
    .unwrap()
    .unwrap();
}

fn assistant_contents(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| match &m["content"] {
            Value::String(text) => json!([{"type":"text","text":text}]),
            content => content.clone(),
        })
        .collect()
}

#[tokio::test]
async fn claude_blocks_survive_executor_sqlite_reload_and_parallel_sequential_continuations() {
    let cases = [
        vec![signed("one", "signature-one")],
        vec![
            signed("one", "signature-one"),
            redacted("opaque-one"),
            signed("two", "signature-two"),
            redacted("opaque-two"),
        ],
        vec![signed("", "signature-empty")],
        vec![redacted("opaque-only")],
        vec![],
    ];
    let mut cases: Vec<_> = cases
        .into_iter()
        .map(|mut thinking| {
            thinking.extend([
                json!({"type":"text","text":"looking"}),
                tool("parallel_a"),
                tool("parallel_b"),
            ]);
            thinking
        })
        .collect();
    cases.push(vec![
        signed("one", "signature-one"),
        json!({"type":"text", "text":"before"}),
        tool("parallel_a"),
        redacted("opaque-middle"),
        signed("", "signature-empty"),
        json!({"type":"text", "text":"between"}),
        tool("parallel_b"),
        signed("last", "signature-last"),
        redacted("opaque-last"),
    ]);
    for first in cases {
        let has_thinking = first.iter().any(|block| {
            matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
        let second = if !has_thinking {
            vec![tool("sequential")]
        } else {
            vec![
                signed("", "signature-sequential"),
                redacted("opaque-sequential"),
                tool("sequential"),
            ]
        };
        let final_blocks = if !has_thinking {
            vec![json!({"type":"text","text":"done"})]
        } else {
            vec![
                signed("", "signature-final"),
                redacted("opaque-final"),
                json!({"type":"text","text":"done"}),
            ]
        };
        let server = server(vec![
            anthropic(&first),
            anthropic(&second),
            anthropic(&final_blocks),
            anthropic(&[json!({"type":"text","text":"reloaded"})]),
        ])
        .await;
        let (_, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let agent = crate::common::create_test_agent(&state.pool, "continuity", None).await;
        let client = super::tool_argument_stream::client_builder(format!("{}/", server.uri()))
            .build()
            .unwrap();
        let mut ctx = super::tool_argument_stream::executor(&state, client);
        ctx.model = Arc::new(MODEL.into());
        ctx.reasoning_effort = Arc::new("high".into());
        ctx.provider_keys.write().unwrap().set(
            saturn::provider_keys::ProviderName::Anthropic,
            "fixture-key".into(),
        );
        execute(&ctx, &agent).await;
        let history = saturn::db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert_eq!(
            history.iter().flat_map(|m| m.content.tool_calls()).count(),
            3,
            "history={} requests={}",
            serde_json::to_string_pretty(&history).unwrap(),
            server.received_requests().await.unwrap().len()
        );
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT message_json FROM agent_history WHERE agent_id = ? ORDER BY rowid",
        )
        .bind(&agent.id)
        .fetch_all(&state.pool)
        .await
        .unwrap();
        let decoded: Vec<ChatMessage> = rows
            .iter()
            .map(|(raw,)| serde_json::from_str(raw).unwrap())
            .collect();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
        execute(&ctx, &agent).await;
        let requests = server.received_requests().await.unwrap();
        let bodies: Vec<Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
        assert_eq!(assistant_contents(&bodies[1]), vec![json!(first)]);
        assert_eq!(
            assistant_contents(&bodies[2]),
            vec![json!(first), json!(second)]
        );
        assert_eq!(
            assistant_contents(&bodies[3]),
            vec![json!(first), json!(second), json!(final_blocks)]
        );
        for (index, ids) in [
            (1, vec!["parallel_a", "parallel_b"]),
            (2, vec!["sequential"]),
        ] {
            let messages = bodies[index]["messages"].as_array().unwrap();
            let last_assistant = messages
                .iter()
                .rposition(|m| m["role"] == "assistant")
                .unwrap();
            let ids_on_wire: Vec<_> = messages[last_assistant + 1..]
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter_map(|p| p["tool_use_id"].as_str())
                .collect();
            assert_eq!(ids_on_wire, ids);
        }
        for body in bodies {
            assert!(!body.to_string().contains("saturn_reasoning_provenance"));
        }
    }
}

#[tokio::test]
async fn claude_opaque_state_is_not_reinterpreted_by_responses_or_gemini() {
    let blocks = vec![
        signed("private summary", "ANTHROPIC_SIGNATURE_SENTINEL"),
        redacted("ANTHROPIC_REDACTED_SENTINEL"),
        json!({"type":"text","text":"done"}),
    ];
    let responses = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"switched\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"fixture\",\"status\":\"completed\"}}\n\n";
    let gemini = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"switched\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let server = server(vec![anthropic(&blocks), responses.into(), gemini.into()]).await;
    let (_, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let agent = crate::common::create_test_agent(&state.pool, "continuity", None).await;
    let client = super::tool_argument_stream::client_builder(format!("{}/", server.uri()))
        .build()
        .unwrap();
    let mut ctx = super::tool_argument_stream::executor(&state, client);
    for (model, provider) in [
        (MODEL, saturn::provider_keys::ProviderName::Anthropic),
        (
            "openai_resp::gpt-5.6",
            saturn::provider_keys::ProviderName::OpenAI,
        ),
        (
            "gemini-3.1-pro-preview",
            saturn::provider_keys::ProviderName::Gemini,
        ),
    ] {
        ctx.model = Arc::new(model.into());
        ctx.provider_keys
            .write()
            .unwrap()
            .set(provider, "fixture-key".into());
        execute(&ctx, &agent).await;
    }
    let requests = server.received_requests().await.unwrap();
    for request in &requests[1..] {
        let body = String::from_utf8(request.body.clone()).unwrap();
        for sentinel in [
            "ANTHROPIC_SIGNATURE_SENTINEL",
            "ANTHROPIC_REDACTED_SENTINEL",
            "saturn_reasoning_provenance",
            "private summary",
        ] {
            assert!(
                !body.contains(sentinel),
                "foreign reasoning leaked: {sentinel}"
            );
        }
        assert!(body.contains("done"));
    }
    let history = saturn::db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let persisted = serde_json::to_string(&history).unwrap();
    assert!(
        persisted.contains("ANTHROPIC_SIGNATURE_SENTINEL"),
        "history={persisted}"
    );
    assert!(persisted.contains("ANTHROPIC_REDACTED_SENTINEL"));
}

#[tokio::test]
async fn opaque_only_final_state_survives_without_inventing_answer_text() {
    for blocks in [
        vec![signed("", "signature-final"), redacted("opaque-final")],
        vec![signed("", "signature-final")],
        vec![redacted("opaque-final")],
        vec![],
    ] {
        let server = server(vec![
            anthropic(&blocks),
            anthropic(&[json!({"type":"text","text":"next"})]),
        ])
        .await;
        let (_, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let agent = crate::common::create_test_agent(&state.pool, "continuity", None).await;
        let client = super::tool_argument_stream::client_builder(format!("{}/", server.uri()))
            .build()
            .unwrap();
        let mut ctx = super::tool_argument_stream::executor(&state, client);
        ctx.model = Arc::new(MODEL.into());
        ctx.provider_keys.write().unwrap().set(
            saturn::provider_keys::ProviderName::Anthropic,
            "fixture-key".into(),
        );
        execute(&ctx, &agent).await;
        let history = saturn::db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(history
            .iter()
            .filter(|m| m.role == genai::chat::ChatRole::Assistant)
            .all(|m| m.content.first_text().is_none_or(str::is_empty)));
        execute(&ctx, &agent).await;
        let requests = server.received_requests().await.unwrap();
        let expected = if blocks.is_empty() {
            vec![]
        } else {
            vec![json!(blocks)]
        };
        assert_eq!(
            assistant_contents(&requests[1].body_json().unwrap()),
            expected
        );
    }
}

fn responses_tool() -> String {
    let reasoning = json!({"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"RESPONSES_OPAQUE"});
    let call = json!({"type":"function_call","id":"fc_fixture","call_id":"response_call",
        "name":"search_agents","arguments":"{}","status":"completed"});
    event(json!({"type":"response.output_item.added","output_index":0,"item":reasoning}))
        + &event(json!({"type":"response.output_item.done","output_index":0,"item":reasoning}))
        + &event(json!({"type":"response.output_item.added","output_index":1,"item":call}))
        + &event(json!({"type":"response.output_item.done","output_index":1,"item":call}))
        + &event(
            json!({"type":"response.completed","response":{"id":"fixture","status":"completed","model":"gpt-5.6","output":[reasoning,call]}}),
        )
}

fn gemini(parts: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]})
    )
}

fn compatible(tool: bool) -> String {
    let delta = if tool {
        json!({"reasoning_content":"COMPATIBLE_REASONING", "tool_calls":[{"index":0,
        "id":"compatible_call","type":"function","function":{"name":"search_agents","arguments":"{}"}}]})
    } else {
        json!({"content":"done"})
    };
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"id":"fixture","object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
        json!({"id":"fixture","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":if tool {"tool_calls"} else {"stop"}}]})
    )
}

#[tokio::test]
async fn native_responses_gemini_and_compatible_continuations_keep_their_own_state() {
    use saturn::provider_keys::ProviderName;
    for (model, provider, first, last, sentinel) in [
        (
            "openai_resp::gpt-5.6",
            ProviderName::OpenAI,
            responses_tool(),
            event(json!({"type":"response.output_text.delta","delta":"done"}))
                + &event(
                    json!({"type":"response.completed","response":{"id":"fixture","status":"completed","model":"gpt-5.6"}}),
                ),
            "RESPONSES_OPAQUE",
        ),
        (
            "gemini-3.1-pro-preview",
            ProviderName::Gemini,
            gemini(
                json!([{"functionCall":{"name":"search_agents","args":{}},"thoughtSignature":"GEMINI_OPAQUE"}]),
            ),
            gemini(json!([{"text":"done"}])),
            "GEMINI_OPAQUE",
        ),
        (
            "deepseek::deepseek-v4-pro",
            ProviderName::DeepSeek,
            compatible(true),
            compatible(false),
            "COMPATIBLE_REASONING",
        ),
        (
            "openai::kimi-k2.6",
            ProviderName::Moonshot,
            compatible(true),
            compatible(false),
            "COMPATIBLE_REASONING",
        ),
    ] {
        let server = server(vec![first, last]).await;
        let (_, state) =
            crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
        let agent = crate::common::create_test_agent(&state.pool, "continuity", None).await;
        let client = super::tool_argument_stream::client_builder(format!("{}/", server.uri()))
            .build()
            .unwrap();
        let mut ctx = super::tool_argument_stream::executor(&state, client);
        ctx.model = Arc::new(model.into());
        ctx.provider_keys
            .write()
            .unwrap()
            .set(provider, "fixture-key".into());
        execute(&ctx, &agent).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            2,
            "{model}: agent={:?} history={}",
            saturn::db::get_agent(&state.pool, &agent.id).await.unwrap(),
            serde_json::to_string(
                &saturn::db::get_history_messages(&state.pool, &agent.id)
                    .await
                    .unwrap()
            )
            .unwrap()
        );
        let body: Value = requests[1].body_json().unwrap();
        let serialized = body.to_string();
        assert_eq!(
            serialized.matches(sentinel).count(),
            1,
            "native state duplicated/lost for {model}: {serialized}"
        );
        assert!(!serialized.contains("saturn_reasoning_provenance"));
        if provider == ProviderName::OpenAI {
            assert!(body["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["encrypted_content"] == sentinel));
        } else if provider == ProviderName::Gemini {
            assert!(body["contents"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["parts"].as_array().unwrap())
                .any(
                    |part| part["thoughtSignature"] == sentinel && part["functionCall"].is_object()
                ));
        } else {
            assert!(body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["reasoning_content"] == sentinel));
        }
    }
}
