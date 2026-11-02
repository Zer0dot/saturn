use crate::common::{body_json, create_test_agent, get_req, json_req, make_test_cookie};
use axum::{
    body::Body,
    http::{Method, StatusCode},
    response::IntoResponse,
    routing::post,
    Router,
};
use saturn::{api::AppState, db, events::SystemEvent};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::{mpsc, Mutex};
use tower::ServiceExt;
use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

const PUBLIC: &str = "ACTIVE PUBLIC partial answer that is deliberately longer than the streaming flush byte threshold so receipt is observable.";

async fn post_json(app: &Router, cookie: &str, id: &str, action: &str, body: Value) -> Value {
    let response = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{id}/{action}"),
            cookie,
            &body,
        ))
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    body_json(response).await
}

async fn execute(ctx: &saturn::executor::ExecutorContext, state: &AppState, id: &str) {
    let (claim, receiver) =
        saturn::dispatcher::claim_dispatch_turn(&state.pool, &state.interrupt_map, id)
            .await
            .unwrap()
            .expect("one queued native turn");
    let agent = db::get_agent(&state.pool, id).await.unwrap().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        ctx.execute_claimed(agent, receiver, claim),
    )
    .await
    .unwrap()
    .unwrap();
    state.interrupt_map.lock().unwrap().remove(id);
}

fn frame(event: Value) -> String {
    format!(
        "event: {}\ndata: {event}\n\n",
        event["type"].as_str().unwrap()
    )
}

fn client(endpoint: String) -> genai::Client {
    super::tool_argument_stream::client_builder(endpoint)
        .build()
        .unwrap()
}

fn executor(state: &AppState, endpoint: String) -> saturn::executor::ExecutorContext {
    let mut ctx = super::tool_argument_stream::executor(state, client(endpoint));
    ctx.model = Arc::new("claude-opus-4-8".into());
    ctx.reasoning_effort = Arc::new("high".into());
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "fixture-key".into(),
    );
    ctx
}

#[tokio::test]
async fn real_executor_freezes_active_public_context_and_runs_both_side_origins_through_promotion()
{
    let mut config = crate::common::test_config();
    config.workspace.enabled = false;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = make_test_cookie(&app, "Side reader").await.unwrap();
    let target = create_test_agent(&state.pool, "Active target", None).await;
    let caller = create_test_agent(&state.pool, "Original asker", None).await;
    crate::common::create_test_message(&state.pool, &target.id, "ACTIVE receiver input").await;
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
    let executing = db::get_agent(&state.pool, &target.id)
        .await
        .unwrap()
        .unwrap();
    let worker =
        tokio::spawn(async move { target_ctx.execute_claimed(executing, receiver, claim).await });
    let full = super::reasoning_continuity::anthropic(&[
        json!({"type":"thinking","thinking":"PRIVATE reasoning","signature":"PRIVATE signature"}),
        json!({"type":"redacted_thinking","data":"PRIVATE opaque"}),
        json!({"type":"text","text":PUBLIC}),
    ]);
    let boundary = full.rfind("event: content_block_stop\n").unwrap();
    let mut events = state.events.subscribe();
    sender
        .send(Ok(full[..boundary].to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let SystemEvent::AgentStreamChunk { agent_id, content } =
                events.recv().await.unwrap()
            {
                if agent_id == target.id && content.contains("ACTIVE PUBLIC") {
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    let before = serde_json::to_string(
        &db::get_history_messages(&state.pool, &target.id)
            .await
            .unwrap(),
    )
    .unwrap();
    let human = post_json(
        &app,
        &cookie,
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
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(super::reasoning_continuity::anthropic(&blocks))
        })
        .expect(6)
        .mount(&scripted)
        .await;
    let ctx = executor(&state, format!("{}/v1/", scripted.uri()));
    crate::common::create_test_message(&state.pool, &caller.id, "CALLER ASK TARGET").await;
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
        let frozen = serde_json::to_string(
            &db::get_history_messages(&state.pool, round["fork_id"].as_str().unwrap())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(frozen.contains("ACTIVE receiver input") && frozen.contains("ACTIVE PUBLIC"));
        assert!(!frozen.contains("PRIVATE "));
    }
    assert!(!worker.is_finished());
    assert_eq!(*observed_interrupt.borrow(), None);
    assert_eq!(
        db::get_agent(&state.pool, &target.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::AgentStatus::Executing
    );
    assert_eq!(
        serde_json::to_string(
            &db::get_history_messages(&state.pool, &target.id)
                .await
                .unwrap()
        )
        .unwrap(),
        before
    );
    let ending = frame(json!({"type":"content_block_delta","index":2,
        "delta":{"type":"text_delta","text":" LATER receiver output"}}))
        + &full[boundary..];
    sender.send(Ok(ending.into())).await.unwrap();
    drop(sender);
    tokio::time::timeout(std::time::Duration::from_secs(20), worker)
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
        let continued = post_json(
            &app,
            &cookie,
            root_fork,
            "follow_up",
            json!({"question":followup,"request_id":followup}),
        )
        .await;
        execute(&ctx, &state, continued["fork_id"].as_str().unwrap()).await;
        assert_eq!(
            db::get_callback(&state.pool, round["callback_id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap()
                .status,
            db::CallbackStatus::Fulfilled
        );
        let after = db::get_agent_inbox(&state.pool, &caller.id, false)
            .await
            .unwrap();
        assert_eq!(
            after.len(),
            principal_inbox.len(),
            "UI followup cannot re-deliver to the original agent"
        );
        let exchange_response = app
            .clone()
            .oneshot(get_req(
                &format!("/api/v1/agents/{root_fork}/ask-exchange"),
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(exchange_response.status(), StatusCode::OK);
        let exchange = body_json(exchange_response).await;
        assert_eq!(exchange["turns"].as_array().unwrap().len(), 2);
        assert_eq!(exchange["turns"][1]["response_payload"], second_answer);
        let promoted = post_json(&app, &cookie, root_fork, "continue", json!({})).await;
        assert_eq!(promoted["parent_id"], Value::Null);
        let history = serde_json::to_string(
            &db::get_history_messages(&state.pool, promoted["id"].as_str().unwrap())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            history.contains(first_answer)
                && history.contains(second_answer)
                && history.contains(followup)
        );
        assert!(!history.contains("LATER receiver output") && !history.contains("PRIVATE "));
        let again = post_json(
            &app,
            &cookie,
            continued["fork_id"].as_str().unwrap(),
            "continue",
            json!({}),
        )
        .await;
        assert_eq!(promoted["id"], again["id"]);
    }
    let response = app
        .oneshot(get_req("/api/v1/agents", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await.as_array().unwrap().len(),
        4,
        "only two explicit promotions add listed agents"
    );
    assert_eq!(caller_round.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unfinished_tool_context_is_projected_as_text_at_provider_boundary() {
    use genai::chat::{ChatMessage, ContentPart, MessageContent, ToolCall, ToolResponse};
    let mut config = crate::common::test_config();
    config.workspace.enabled = false;
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    let cookie = make_test_cookie(&app, "Tool snapshot reader")
        .await
        .unwrap();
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
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(super::reasoning_continuity::anthropic(&[
                    json!({"type":"text", "text":"snapshot answer"}),
                ]))
        })
        .expect(1)
        .mount(&server)
        .await;
    let root = post_json(
        &app,
        &cookie,
        &target.id,
        "ask",
        json!({"question":"TOOL BOUNDARY QUESTION"}),
    )
    .await;
    let ctx = executor(&state, format!("{}/v1/", server.uri()));
    execute(&ctx, &state, root["fork_id"].as_str().unwrap()).await;
    assert_eq!(
        db::get_callback(&state.pool, root["callback_id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap()
            .response_payload
            .as_deref(),
        Some("snapshot answer")
    );
}
