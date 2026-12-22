use crate::common::{
    create_test_agent, create_test_message, drain, llm_client, llm_requests, mock_llm, run_turn,
    sse_events, test_app_with_config_and_state, test_config, test_executor,
};
use futures::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, StreamEnd, ToolCall};
use genai::resolver::{AuthData, AuthResolver, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use saturn::db;
use saturn::events::SystemEvent;
use saturn::executor::ExecutorContext;
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};

const MODEL: &str = "openai_resp::gpt-5.6";

pub(super) fn client_builder(endpoint: String) -> genai::ClientBuilder {
    Client::builder()
        .with_auth_resolver(AuthResolver::from_resolver_fn(|_| {
            Ok(Some(AuthData::from_single("fixture-key")))
        }))
        .with_service_target_resolver(ServiceTargetResolver::from_resolver_fn(
            move |mut target: ServiceTarget| {
                target.endpoint = Endpoint::from_owned(endpoint.clone());
                target.auth = AuthData::from_single("fixture-key");
                Ok(target)
            },
        ))
}

fn item(index: usize, arguments: &str) -> Value {
    json!({"type":"function_call", "id":format!("fc_{index}"),
        "call_id":format!("call_{index}"), "name":format!("record_{index}"), "arguments":arguments})
}

fn added(index: usize) -> Value {
    json!({"type":"response.output_item.added", "output_index":index, "item":item(index, "")})
}

fn delta(index: usize, arguments: &str) -> Value {
    json!({"type":"response.function_call_arguments.delta", "output_index":index,
        "item_id":format!("fc_{index}"), "delta":arguments})
}

fn done(index: usize, item: Value) -> Value {
    json!({"type":"response.output_item.done", "output_index":index, "item":item})
}

fn completed() -> Value {
    json!({"type":"response.completed", "response":{"id":"fixture", "status":"completed",
        "model":"gpt-5.6"}})
}

async fn stream_end(events: &[Value], options: ChatOptions) -> StreamEnd {
    let server = mock_llm(vec![sse_events(events)]).await;
    let mut response = llm_client(&format!("{}/v1/", server.uri()))
        .exec_chat_stream(
            MODEL,
            ChatRequest::from_user("record fixture"),
            Some(&options),
        )
        .await
        .unwrap();
    let mut end = None;
    while let Some(event) = response.stream.next().await {
        if let ChatStreamEvent::End(event) = event.unwrap() {
            assert!(end.is_none(), "exactly one terminal event");
            end = Some(event);
        }
    }
    end.expect("terminal event")
}

async fn capture(events: &[Value]) -> Vec<ToolCall> {
    let options = ChatOptions::default().with_capture_tool_calls(true);
    let end = stream_end(events, options).await;
    end.captured_into_tool_calls().unwrap_or_default()
}

#[tokio::test]
async fn responses_final_item_supplies_complete_function_arguments() {
    let args = json!({"text":"quotes \" slash \\ newline\n雪", "nested":{"parameters":{"list":[1,true,null]}}});
    let raw = args.to_string();
    for prefix in ["", &raw[..15], &raw] {
        for include_added in [true, false] {
            let mut events = vec![];
            if include_added {
                events.push(added(0));
            }
            if !prefix.is_empty() {
                events.push(delta(0, prefix));
            }
            events.push(done(0, item(0, &raw)));
            events.push(completed());
            let calls = capture(&events).await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].call_id, "call_0");
            assert_eq!(calls[0].fn_name, "record_0");
            assert_eq!(calls[0].fn_arguments, args);
        }
    }
}

#[tokio::test]
async fn responses_interleaved_final_items_keep_call_identity_and_arguments() {
    let args = [
        json!({"value":"first 雪"}),
        json!({"nested":{"parameters":[2,false,null]}}),
    ];
    let raws = args.each_ref().map(Value::to_string);
    let mut complete = completed();
    complete["response"]["output"] = json!([
        item(0, &raws[0]), {"type":"message", "id":"text", "content":[]}, item(2, &raws[1])]);
    let events = [
        added(2),
        added(0),
        delta(2, &raws[1][..10]),
        delta(0, &raws[0][..10]),
        delta(0, &raws[0][10..]),
        done(2, item(2, &raws[1])),
        done(0, item(0, &raws[0])),
        complete,
    ];
    let calls = capture(&events).await;
    assert_eq!(calls.len(), 2);
    for (call, index, args) in [(&calls[0], 0, &args[0]), (&calls[1], 2, &args[1])] {
        assert_eq!(call.call_id, format!("call_{index}"));
        assert_eq!(call.fn_name, format!("record_{index}"));
        assert_eq!(&call.fn_arguments, args);
    }
}

#[tokio::test]
async fn responses_custom_input_stays_raw_even_when_it_is_json() {
    for raw in [r#"{"looks_like_json":true}"#, "*** patch\n+雪\n"] {
        let custom = json!({"type":"custom_tool_call", "id":"custom_0", "call_id":"call_custom",
            "name":"patch", "input":raw});
        let mut start = custom.clone();
        start["input"] = json!("");
        let mut complete = completed();
        complete["response"]["output"] = json!([custom]);
        let events = [
            json!({"type":"response.output_item.added", "output_index":0, "item":start}),
            json!({"type":"response.custom_tool_call_input.delta", "output_index":0,
                "item_id":"custom_0", "delta":&raw[..5]}),
            done(0, custom),
            complete,
        ];
        let calls = capture(&events).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "call_custom");
        assert_eq!(calls[0].fn_name, "patch");
        assert_eq!(calls[0].fn_arguments, Value::String(raw.into()));
    }
}

/// Responses-model executor over `state` that sends every call via `client`;
/// leaves `state`'s BYOK keys untouched so callers choose their own.
pub(super) fn executor(state: &saturn::api::AppState, client: Client) -> ExecutorContext {
    let keys = state.provider_keys.read().unwrap().clone();
    let ctx = ExecutorContext {
        client,
        ..test_executor(state, MODEL, "http://127.0.0.1:1/")
    };
    *state.provider_keys.write().unwrap() = keys;
    ctx
}

#[tokio::test]
async fn final_arguments_reach_dispatch_history_events_and_provider_replay_once() {
    let dir = tempfile::tempdir().unwrap();
    let args = [
        json!({"path":dir.path().join("a.txt"), "content":"first \"quoted\"\n雪",
            "nested":{"parameters":{"n":1,"ok":true,"empty":null}}}),
        json!({"path":dir.path().join("b.txt"), "content":"second \\ escaped",
            "nested":{"parameters":[2,false,null]}}),
    ];
    let mut first = vec![];
    for (index, args) in args.iter().enumerate() {
        let mut full = item(index, &args.to_string());
        full["name"] = json!("write_file");
        let mut start = full.clone();
        start["arguments"] = json!("");
        first.push(json!({"type":"response.output_item.added", "output_index":index,"item":start}));
        if index == 0 {
            first.push(delta(index, r#"{"path":"#));
        }
        first.push(done(index, full));
    }
    first.push(completed());
    let text = json!({"type":"response.output_text.delta", "delta":"recorded"});
    let server = mock_llm(vec![sse_events(&first), sse_events(&[text, completed()])]).await;
    let (_, state) = test_app_with_config_and_state(test_config()).await;
    let agent = create_test_agent(&state.pool, "recorder", None).await;
    create_test_message(&state.pool, &agent.id, "record twice").await;
    // Pin official-origin cache serialization to loopback.
    let http = reqwest013::Client::builder()
        .no_proxy()
        .redirect(reqwest013::redirect::Policy::none())
        .resolve("api.openai.com", *server.address())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let client = client_builder("http://api.openai.com/v1/".into())
        .with_reqwest(http)
        .build()
        .unwrap();
    let ctx = ExecutorContext {
        workspace_dir: Some(dir.path().to_path_buf()),
        ..executor(&state, client)
    };
    ctx.provider_keys
        .write()
        .unwrap()
        .set(ProviderName::OpenAI, "test-key".into());
    let mut events = state.events.subscribe();
    run_turn(&ctx, &agent).await;
    for (index, filename) in ["a.txt", "b.txt"].into_iter().enumerate() {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(filename)).unwrap(),
            args[index]["content"].as_str().unwrap()
        );
    }
    let history = db::get_history_messages(&state.pool, &agent.id)
        .await
        .unwrap();
    let captured: Vec<_> = history
        .iter()
        .flat_map(|m| m.content.tool_calls())
        .collect();
    assert_eq!(captured.len(), 2);
    for (index, call) in captured.iter().enumerate() {
        assert_eq!(call.call_id, format!("call_{index}"));
        assert_eq!(call.fn_name, "write_file");
        assert_eq!(call.fn_arguments, args[index]);
    }
    let mut streamed = vec![];
    for event in drain(&mut events) {
        if let SystemEvent::AgentHistoryUpdated { entry, .. } = event {
            if let Ok(message) = serde_json::from_value::<ChatMessage>(entry) {
                streamed.extend(message.content.tool_calls().into_iter().cloned());
            }
        }
    }
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(captured).unwrap()
    );
    let [first, second] = <[Value; 2]>::try_from(llm_requests(&server).await).unwrap();
    for tool in first["tools"].as_array().unwrap() {
        assert_eq!(
            tool["strict"], false,
            "optional tool arguments stay optional"
        );
    }
    assert_eq!(first["prompt_cache_options"]["mode"], "explicit");
    assert!(first["input"].as_array().unwrap().iter().any(|item| {
        item["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|p| p.get("prompt_cache_breakpoint").is_some())
        })
    }));
    let input = second["input"].as_array().unwrap();
    let replayed: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(replayed.len(), 2);
    for (index, call) in replayed.iter().enumerate() {
        assert_eq!(call["call_id"], format!("call_{index}"));
        assert_eq!(call["name"], "write_file");
        assert_eq!(
            serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
            args[index]
        );
    }
    let outputs = input
        .iter()
        .filter(|item| item["type"] == "function_call_output");
    assert_eq!(outputs.count(), 2);
}

#[tokio::test]
async fn responses_usage_keeps_normalized_cache_and_reasoning_counts() {
    let mut complete = completed();
    complete["response"]["usage"] = json!({
        "input_tokens":100, "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":20},
        "output_tokens":30, "output_tokens_details":{"reasoning_tokens":10}, "total_tokens":130,
    });
    let options = ChatOptions::default().with_capture_usage(true);
    let usage = stream_end(&[complete], options).await.captured_usage;
    let usage = usage.expect("captured usage");
    assert_eq!(usage.prompt_tokens, Some(100));
    assert_eq!(usage.completion_tokens, Some(30));
    assert_eq!(usage.total_tokens, Some(130));
    let prompt = usage.prompt_tokens_details.unwrap();
    assert_eq!(prompt.cached_tokens, Some(60));
    assert_eq!(prompt.cache_creation_tokens, Some(20));
    assert_eq!(
        usage.completion_tokens_details.unwrap().reasoning_tokens,
        Some(10)
    );
}
