use crate::common::{
    anthropic_sse, create_test_agent, create_test_message, llm_requests, mock_llm, run_turn,
    sse_events, test_app_with_config_and_state, test_config, test_executor,
};
use genai::chat::{ChatMessage, ChatRole};
use saturn::api::AppState;
use saturn::db::{self, Agent};
use saturn::executor::ExecutorContext;
use saturn::provider_keys::{ProviderKeys, ProviderName};
use serde_json::{json, Value};
use std::sync::Arc;
use wiremock::MockServer;

const MODEL: &str = "claude-opus-4-8";

/// Anthropic stream of `blocks`, ending on `tool_use` when one is present.
pub(super) fn anthropic(blocks: &[Value]) -> String {
    anthropic_sse(blocks, None)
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

/// A provider scripted with `bodies` and a fresh app with one agent.
async fn fixture(bodies: Vec<String>) -> (MockServer, AppState, Agent) {
    let server = mock_llm(bodies).await;
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "continuity", None).await;
    (server, state, agent)
}

fn executor(state: &AppState, server: &MockServer, model: &str) -> ExecutorContext {
    test_executor(state, model, &format!("{}/", server.uri()))
}

async fn execute(ctx: &ExecutorContext, agent: &Agent) {
    create_test_message(&ctx.pool, &agent.id, "continue fixture").await;
    run_turn(ctx, agent).await;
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
        let (server, state, agent) = fixture(vec![
            anthropic(&first),
            anthropic(&second),
            anthropic(&final_blocks),
            anthropic(&[json!({"type":"text","text":"reloaded"})]),
        ])
        .await;
        let ctx = ExecutorContext {
            reasoning_effort: Arc::new("high".into()),
            ..executor(&state, &server, MODEL)
        };
        execute(&ctx, &agent).await;
        let history = db::get_history_messages(&state.pool, &agent.id)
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
        let bodies = llm_requests(&server).await;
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
    let responses = sse_events(&[
        json!({"type":"response.output_text.delta","delta":"switched"}),
        json!({"type":"response.completed","response":{"id":"fixture","status":"completed"}}),
    ]);
    let switched = gemini(json!([{"text":"switched"}]));
    let (server, state, agent) = fixture(vec![anthropic(&blocks), responses, switched]).await;
    for model in [MODEL, "openai_resp::gpt-5.6", "gemini-3.1-pro-preview"] {
        execute(&executor(&state, &server, model), &agent).await;
    }
    for body in &llm_requests(&server).await[1..] {
        let body = body.to_string();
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
    let history = db::get_history_messages(&state.pool, &agent.id)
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
        let (server, state, agent) = fixture(vec![
            anthropic(&blocks),
            anthropic(&[json!({"type":"text","text":"next"})]),
        ])
        .await;
        let ctx = executor(&state, &server, MODEL);
        execute(&ctx, &agent).await;
        let history = db::get_history_messages(&state.pool, &agent.id)
            .await
            .unwrap();
        assert!(history
            .iter()
            .filter(|m| m.role == ChatRole::Assistant)
            .all(|m| m.content.first_text().is_none_or(str::is_empty)));
        execute(&ctx, &agent).await;
        let expected = if blocks.is_empty() {
            vec![]
        } else {
            vec![json!(blocks)]
        };
        let requests = llm_requests(&server).await;
        assert_eq!(assistant_contents(&requests[1]), expected, "{blocks:?}");
    }
}

fn responses_tool() -> String {
    let reasoning = json!({"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"RESPONSES_OPAQUE"});
    let call = json!({"type":"function_call","id":"fc_fixture","call_id":"response_call",
        "name":"search_agents","arguments":"{}","status":"completed"});
    sse_events(&[
        json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.added","output_index":1,"item":call}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{"id":"fixture","status":"completed",
            "model":"gpt-5.6","output":[reasoning,call]}}),
    ])
}

fn gemini(parts: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]})
    )
}

fn compatible(tool: bool) -> String {
    let delta = if tool {
        json!({"reasoning_content":"COMPATIBLE_REASONING",
        "reasoning_details":[{"type":"reasoning.text","text":"GATEWAY_ONLY","index":0}],
        "tool_calls":[{"index":0,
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
    for (model, provider, first, last, sentinel) in [
        (
            "openai_resp::gpt-5.6",
            ProviderName::OpenAI,
            responses_tool(),
            sse_events(&[
                json!({"type":"response.output_text.delta","delta":"done"}),
                json!({"type":"response.completed","response":{"id":"fixture",
                    "status":"completed","model":"gpt-5.6"}}),
            ]),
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
        let (server, state, agent) = fixture(vec![first, last]).await;
        let ctx = executor(&state, &server, model);
        // Only `provider` holds a key: `openai::kimi-*` must use Moonshot's slot.
        let mut keys = ProviderKeys::empty();
        keys.set(provider, "test-key".into());
        *ctx.provider_keys.write().unwrap() = keys;
        execute(&ctx, &agent).await;
        let requests = llm_requests(&server).await;
        assert_eq!(
            requests.len(),
            2,
            "{model}: agent={:?} history={:?}",
            db::get_agent(&state.pool, &agent.id).await.unwrap(),
            db::get_history_messages(&state.pool, &agent.id)
                .await
                .unwrap()
        );
        let body = &requests[1];
        let serialized = body.to_string();
        assert_eq!(
            serialized.matches(sentinel).count(),
            1,
            "native state duplicated/lost for {model}: {serialized}"
        );
        assert!(!serialized.contains("saturn_reasoning_provenance"));
        assert!(
            !serialized.contains("reasoning_details"),
            "{model}: strict OpenAI-wire endpoints reject the field"
        );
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
