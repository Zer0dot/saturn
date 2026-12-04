use futures::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, ToolCall};
use genai::resolver::{AuthData, AuthResolver, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use serde_json::{json, Value};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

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

fn client(endpoint: String) -> Client {
    client_builder(endpoint)
        .build()
        .expect("genai client builds")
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

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

async fn capture(events: &[Value]) -> Vec<ToolCall> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(events)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let options = ChatOptions::default().with_capture_tool_calls(true);
    let mut response = client(format!("{}/v1/", server.uri()))
        .exec_chat_stream(
            MODEL,
            ChatRequest::from_user("record fixture"),
            Some(&options),
        )
        .await
        .unwrap();
    let mut calls = None;
    while let Some(event) = response.stream.next().await {
        if let ChatStreamEvent::End(end) = event.unwrap() {
            assert!(calls.is_none(), "exactly one terminal event");
            calls = Some(end.captured_into_tool_calls().unwrap_or_default());
        }
    }
    calls.expect("terminal event")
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

pub(super) fn executor(
    state: &saturn::api::AppState,
    client: Client,
) -> saturn::executor::ExecutorContext {
    let sandbox = std::sync::Arc::new(
        saturn::tools::sandbox::SandboxPolicy::from_config(&state.config.tools.sandbox).unwrap(),
    );
    saturn::executor::ExecutorContext {
        pool: state.pool.clone(),
        model: std::sync::Arc::new("openai_resp::gpt-5.6".to_string()),
        reasoning_effort: std::sync::Arc::new("off".into()),
        tools_config: state.config.tools.clone(),
        workspace_config: state.config.workspace.clone(),
        mcp_config: state.config.mcp.clone(),
        limits_config: state.config.limits.clone(),
        skills_config: state.config.skills.clone(),
        api_config: state.config.api.clone(),
        context_config: state.config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: state.config.uploads.dir.clone(),
        events: state.events.clone(),
        sandbox,
        protected_paths: std::sync::Arc::new(
            saturn::tools::protected::ProtectedPaths::from_config(&[]),
        ),
        client,
        resolved_tiers: std::sync::Arc::new(state.tiers.read().unwrap().clone()),
        workspace_dir: None,
        shared_dir: None,
        credential_key: state.credential_key.clone(),
        mcp: state.mcp.clone(),
        demos: state.demos.clone(),
        interrupt_map: state.interrupt_map.clone(),
        provider_keys: state.provider_keys.clone(),
        models_overrides: state.models_overrides.clone(),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        watcher_runtime: state.watcher.clone(),
        github_config: state.config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Default::default(),
    }
}

#[derive(Clone)]
struct ToolTurn {
    first: String,
    final_answer: String,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl wiremock::Respond for ToolTurn {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let round = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(if round == 0 {
                &self.first
            } else {
                &self.final_answer
            })
    }
}

#[tokio::test]
async fn final_arguments_reach_dispatch_history_events_and_provider_replay_once() {
    use saturn::db;
    use saturn::events::SystemEvent;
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
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ToolTurn {
            first: sse(&first),
            final_answer: sse(&[
                json!({"type":"response.output_text.delta", "delta":"recorded"}),
                completed(),
            ]),
            calls: count.clone(),
        })
        .expect(2)
        .mount(&server)
        .await;
    let (_, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let agent = db::create_agent(
        &state.pool,
        "recorder",
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    crate::common::create_test_message(&state.pool, &agent.id, "record twice").await;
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
    let mut ctx = executor(&state, client);
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "fixture-key".into(),
    );
    ctx.workspace_dir = Some(dir.path().to_path_buf());
    let mut events = state.events.subscribe();
    let (_keep, interrupt_rx) = tokio::sync::watch::channel(None);
    ctx.execute(agent.clone(), interrupt_rx).await.unwrap();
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
    while let Ok(event) = events.try_recv() {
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
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
    let requests = server.received_requests().await.unwrap();
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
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
    let second: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let replayed: Vec<_> = second["input"]
        .as_array()
        .unwrap()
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
    assert_eq!(
        second["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count(),
        2
    );
}

#[tokio::test]
async fn responses_usage_keeps_normalized_cache_and_reasoning_counts() {
    let server = MockServer::start().await;
    let mut complete = completed();
    complete["response"]["usage"] = json!({
        "input_tokens":100, "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":20},
        "output_tokens":30, "output_tokens_details":{"reasoning_tokens":10}, "total_tokens":130,
    });
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(&[complete])),
        )
        .expect(1)
        .mount(&server)
        .await;
    let options = ChatOptions::default().with_capture_usage(true);
    let mut response = client(format!("{}/v1/", server.uri()))
        .exec_chat_stream(MODEL, ChatRequest::from_user("usage"), Some(&options))
        .await
        .unwrap();
    let mut usage = None;
    while let Some(event) = response.stream.next().await {
        if let ChatStreamEvent::End(end) = event.unwrap() {
            usage = end.captured_usage;
        }
    }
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
