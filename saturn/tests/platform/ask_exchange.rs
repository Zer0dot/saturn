use crate::common::{
    agent_row, anthropic_sse, callback_row, create_test_agent, create_test_message, sse_events,
    test_app_with_config_and_state, test_config, test_executor, Api, Tap,
};
use axum::{body::Body, response::IntoResponse, routing::post, Router};
use saturn::{api::AppState, db, events::SystemEvent, executor::ExecutorContext};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

const PUBLIC: &str = "ACTIVE PUBLIC partial answer that is deliberately longer than the streaming flush byte threshold so receipt is observable.";

async fn app_state() -> (Router, AppState) {
    let mut config = test_config();
    config.workspace.enabled = false;
    test_app_with_config_and_state(config).await
}

async fn act(api: &Api, id: &str, action: &str, body: Value) -> Value {
    let reply = api
        .post(&format!("/api/v1/agents/{id}/{action}"), body)
        .await;
    assert!(
        reply.status.is_success(),
        "{}: {}",
        reply.status,
        reply.text
    );
    reply.body
}

async fn execute(ctx: &ExecutorContext, state: &AppState, id: &str) {
    let (claim, receiver) =
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, id)
            .await
            .unwrap()
            .expect("one queued native turn");
    let agent = agent_row(&state.pool, id).await;
    tokio::time::timeout(
        Duration::from_secs(20),
        ctx.execute_claimed(agent, receiver, claim),
    )
    .await
    .unwrap()
    .unwrap();
    state.interrupt_map.lock().unwrap().remove(id);
}

fn executor(state: &AppState, endpoint: String) -> ExecutorContext {
    let mut ctx = test_executor(state, "claude-opus-4-8", &endpoint);
    ctx.reasoning_effort = Arc::new("high".into());
    ctx
}

async fn history_json(pool: &SqlitePool, id: &str) -> String {
    let history = db::get_history_messages(pool, id).await.unwrap();
    serde_json::to_string(&history).unwrap()
}

fn sse_reply(blocks: &[Value]) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(anthropic_sse(blocks, None))
}

#[tokio::test]
async fn real_executor_freezes_active_public_context_and_runs_both_side_origins_through_promotion()
{
    let (app, state) = app_state().await;
    let api = Api::login(&app, "Side reader").await;
    let target = create_test_agent(&state.pool, "Active target", None).await;
    let caller = create_test_agent(&state.pool, "Original asker", None).await;
    create_test_message(&state.pool, &target.id, "ACTIVE receiver input").await;
    let (claim, receiver) =
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, &target.id)
            .await
            .unwrap()
            .unwrap();
    let observed_interrupt = receiver.clone();
    let (sender, stream) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
    let stream = Arc::new(Mutex::new(Some(stream)));
    let provider = Router::new().route(
        "/v1/messages",
        post(move || {
            let stream = stream.clone();
            async move {
                let stream = stream.lock().await.take().expect("one receiver request");
                (
                    [("content-type", "text/event-stream")],
                    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(stream)),
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
    let target_ctx = executor(&state, format!("http://{address}/v1/"));
    let executing = agent_row(&state.pool, &target.id).await;
    let worker =
        tokio::spawn(async move { target_ctx.execute_claimed(executing, receiver, claim).await });
    let full = anthropic_sse(
        &[
            json!({"type":"thinking","thinking":"PRIVATE reasoning","signature":"PRIVATE signature"}),
            json!({"type":"redacted_thinking","data":"PRIVATE opaque"}),
            json!({"type":"text","text":PUBLIC}),
        ],
        None,
    );
    let boundary = full.rfind("event: content_block_stop\n").unwrap();
    let mut events = state.events.subscribe();
    let mut tap = Tap::new(&state.events, &[&target.id]);
    sender
        .send(Ok(full[..boundary].to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = tap.next().await;
            let text = event["content"].as_str().unwrap_or_default();
            if event["type"] == "agent_stream_chunk" && text.contains("ACTIVE PUBLIC") {
                break;
            }
        }
    })
    .await
    .unwrap();
    let before = history_json(&state.pool, &target.id).await;
    let human = act(
        &api,
        &target.id,
        "ask",
        json!({"question":"HUMAN QUESTION"}),
    )
    .await;

    let scripted = MockServer::start().await;
    let caller_round = Arc::new(AtomicUsize::new(0));
    let next = caller_round.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body = std::str::from_utf8(&request.body).unwrap();
            let blocks = if body.contains("CALLER ASK TARGET") {
                if next.fetch_add(1, Ordering::SeqCst) == 0 {
                    vec![
                        json!({"type":"tool_use","id":"ask_target","name":"ask_agent",
                    "input":{"target_agent":"Active target","question":"AGENT QUESTION"}}),
                    ]
                } else {
                    vec![json!({"type":"text","text":"caller keeps its own turn"})]
                }
            } else if body.contains("HUMAN FOLLOWUP") {
                assert!(body.contains("human first answer") && body.contains("HUMAN QUESTION"));
                vec![json!({"type":"text","text":"human second answer"})]
            } else if body.contains("AGENT FOLLOWUP") {
                assert!(body.contains("agent first answer") && body.contains("AGENT QUESTION"));
                vec![json!({"type":"text","text":"agent side second answer"})]
            } else if body.contains("HUMAN QUESTION") {
                assert!(body.contains("ACTIVE PUBLIC"));
                vec![json!({"type":"text","text":"human first answer"})]
            } else {
                assert!(body.contains("AGENT QUESTION") && body.contains("ACTIVE PUBLIC"));
                vec![json!({"type":"text","text":"agent first answer"})]
            };
            assert!(!body.contains("PRIVATE ") && !body.contains("LATER receiver output"));
            sse_reply(&blocks)
        })
        .expect(6)
        .mount(&scripted)
        .await;
    let ctx = executor(&state, format!("{}/v1/", scripted.uri()));
    create_test_message(&state.pool, &caller.id, "CALLER ASK TARGET").await;
    execute(&ctx, &state, &caller.id).await;
    let agent_round = loop {
        if let SystemEvent::AgentAskAgent {
            fork_id,
            callback_id,
            ..
        } = events.recv().await.unwrap()
        {
            break json!({"fork_id":fork_id,"callback_id":callback_id});
        }
    };
    for round in [&human, &agent_round] {
        let frozen = history_json(&state.pool, round["fork_id"].as_str().unwrap()).await;
        assert!(frozen.contains("ACTIVE receiver input") && frozen.contains("ACTIVE PUBLIC"));
        assert!(!frozen.contains("PRIVATE "));
    }
    assert!(!worker.is_finished());
    assert_eq!(*observed_interrupt.borrow(), None);
    assert_eq!(
        agent_row(&state.pool, &target.id).await.status,
        db::AgentStatus::Executing
    );
    assert_eq!(history_json(&state.pool, &target.id).await, before);
    let ending = sse_events(&[json!({"type":"content_block_delta","index":2,
        "delta":{"type":"text_delta","text":" LATER receiver output"}})])
        + &full[boundary..];
    sender.send(Ok(ending.into())).await.unwrap();
    drop(sender);
    tokio::time::timeout(Duration::from_secs(20), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    state.interrupt_map.lock().unwrap().remove(&target.id);
    server.abort();

    for (round, followup, first_answer, second_answer) in [
        (
            &human,
            "HUMAN FOLLOWUP",
            "human first answer",
            "human second answer",
        ),
        (
            &agent_round,
            "AGENT FOLLOWUP",
            "agent first answer",
            "agent side second answer",
        ),
    ] {
        let root_fork = round["fork_id"].as_str().unwrap();
        execute(&ctx, &state, root_fork).await;
        let principal_inbox = db::get_agent_inbox(&state.pool, &caller.id, false)
            .await
            .unwrap();
        let continued = act(
            &api,
            root_fork,
            "follow_up",
            json!({"question":followup,"request_id":followup}),
        )
        .await;
        execute(&ctx, &state, continued["fork_id"].as_str().unwrap()).await;
        let callback = callback_row(&state.pool, round["callback_id"].as_str().unwrap()).await;
        assert_eq!(callback.status, db::CallbackStatus::Fulfilled);
        let after = db::get_agent_inbox(&state.pool, &caller.id, false)
            .await
            .unwrap();
        assert_eq!(
            after.len(),
            principal_inbox.len(),
            "UI followup cannot re-deliver to the original agent"
        );
        let exchange = api
            .get(&format!("/api/v1/agents/{root_fork}/ask-exchange"))
            .await
            .ok();
        assert_eq!(exchange["turns"].as_array().unwrap().len(), 2);
        assert_eq!(exchange["turns"][1]["response_payload"], second_answer);
        let promoted = act(&api, root_fork, "continue", json!({})).await;
        assert_eq!(promoted["parent_id"], Value::Null);
        let history = history_json(&state.pool, promoted["id"].as_str().unwrap()).await;
        assert!(
            history.contains(first_answer)
                && history.contains(second_answer)
                && history.contains(followup)
        );
        assert!(!history.contains("LATER receiver output") && !history.contains("PRIVATE "));
        let continued_fork = continued["fork_id"].as_str().unwrap();
        let again = act(&api, continued_fork, "continue", json!({})).await;
        assert_eq!(promoted["id"], again["id"]);
    }
    let listed = api.get("/api/v1/agents").await.ok();
    assert_eq!(
        listed.as_array().unwrap().len(),
        4,
        "only two explicit promotions add listed agents"
    );
    assert_eq!(caller_round.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unfinished_tool_context_is_projected_as_text_at_provider_boundary() {
    use genai::chat::{ChatMessage, ContentPart, MessageContent, ToolCall, ToolResponse};
    let (app, state) = app_state().await;
    let api = Api::login(&app, "Tool snapshot reader").await;
    let target = create_test_agent(&state.pool, "Tool target", None).await;
    let call: ToolCall = serde_json::from_value(
        json!({"call_id":"observed", "fn_name":"read_file", "fn_arguments":{"path":"fixture.txt"}}),
    )
    .unwrap();
    for message in [
        ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ReasoningContent("PRIVATE reasoning".into()),
            ContentPart::ThoughtSignature("PRIVATE signature".into()),
            ContentPart::ToolCall(call),
        ])),
        ChatMessage::from(ToolResponse::new("observed", "KNOWN TOOL OUTPUT")),
    ] {
        db::append_history_message(&state.pool, &target.id, &message, None, Some("self"))
            .await
            .unwrap();
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let raw = serde_json::to_string(&body["messages"]).unwrap();
            assert!(raw.contains("read_file") && raw.contains("KNOWN TOOL OUTPUT"));
            assert!(!raw.contains("PRIVATE "));
            for message in body["messages"].as_array().unwrap() {
                if let Some(parts) = message["content"].as_array() {
                    assert!(parts.iter().all(|p| !matches!(
                        p["type"].as_str(),
                        Some("tool_use" | "tool_result" | "thinking" | "redacted_thinking")
                    )));
                }
            }
            sse_reply(&[json!({"type":"text", "text":"snapshot answer"})])
        })
        .expect(1)
        .mount(&server)
        .await;
    let question = json!({"question":"TOOL BOUNDARY QUESTION"});
    let root = act(&api, &target.id, "ask", question).await;
    let ctx = executor(&state, format!("{}/v1/", server.uri()));
    execute(&ctx, &state, root["fork_id"].as_str().unwrap()).await;
    let callback = callback_row(&state.pool, root["callback_id"].as_str().unwrap()).await;
    assert_eq!(
        callback.response_payload.as_deref(),
        Some("snapshot answer")
    );
}
