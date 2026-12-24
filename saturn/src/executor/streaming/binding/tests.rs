use super::*;
use crate::executor::{ExecutorContext, ExecutorError};
use crate::{interrupt::InterruptCause, test_support};
use genai::chat::ChatRole;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use tokio::sync::watch;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const OPUS: &str = "anthropic::claude-opus-5-6";
const CONTROL: &str = "/thinking/block_binding/prefix_mismatch_behavior";
const ERROR: &str = "The block is bound to a different conversation";

fn executor(pool: &db::SqlitePool, server: &MockServer, model: &str) -> ExecutorContext {
    let mut executor = ExecutorContext::for_tests(pool.clone(), crate::Config::default());
    executor.model = Arc::new(model.into());
    executor.reasoning_effort = Arc::new("high".into());
    let url = format!("{}/v1/", server.uri());
    let resolve = move |mut target: genai::ServiceTarget| {
        target.endpoint = Endpoint::from_owned(url.clone());
        target.auth = AuthData::from_single("test-key");
        Ok(target)
    };
    executor.client = genai::Client::builder()
        .with_service_target_resolver(ServiceTargetResolver::from_resolver_fn(resolve))
        .build()
        .unwrap();
    executor
        .provider_keys
        .write()
        .unwrap()
        .set(ProviderName::Anthropic, "test-key".into());
    executor
}

async fn queue(pool: &db::SqlitePool, id: &str) {
    db::create_message(
        pool,
        db::NewMessage::new(&db::MessageSender::System, id, "go"),
    )
    .await
    .unwrap();
}

fn rejection(message: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(
        json!({"type":"error","error":{"type":"invalid_request_error","message":message}}),
    )
}

fn response(
    blocks: Vec<Value>,
    drops: Vec<Value>,
    final_report: Option<Vec<Value>>,
) -> ResponseTemplate {
    let mut body = String::new();
    let mut frame = |event: &str, mut data: Value| {
        data["type"] = json!(event);
        body.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    };
    let mut message = json!({"input_transformations":drops});
    if !drops.is_empty() {
        message["usage"] = json!({"input_tokens": 500_000, "output_tokens": 5});
    }
    frame("message_start", json!({"message":message}));
    let tool = blocks.iter().any(|b| b["type"] == "tool_use");
    for (index, block) in blocks.into_iter().enumerate() {
        frame(
            "content_block_start",
            json!({"index":index,"content_block":block}),
        );
        frame("content_block_stop", json!({"index":index}));
    }
    let stop = if tool { "tool_use" } else { "end_turn" };
    let mut delta = json!({"delta":{"stop_reason":stop}});
    if let Some(report) = final_report {
        delta["input_transformations"] = json!(report)
    }
    frame("message_delta", delta);
    frame("message_stop", json!({}));
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn drop_at(i: usize, j: usize) -> Value {
    json!({"type":"thinking_dropped","reason":"prefix_binding_mismatch","path":format!("messages.{i}.content.{j}")})
}

#[tokio::test]
async fn tool_round_retries_only_the_request_and_remembers_drops_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = config::DatabaseConfig {
        path: dir.path().join("history.db").to_str().unwrap().into(),
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    db::ensure_system_user(&pool).await.unwrap();
    let agent = test_support::agent(&pool, "binding").await;
    let server = MockServer::start().await;
    let text = json!({"type":"text","text":"done"});
    let replies = Mutex::new(
        vec![
            response(
                vec![
                    json!({"type":"thinking","thinking":"","signature":"old"}),
                    json!({"type":"redacted_thinking","data":"opaque"}),
                    json!({"type":"tool_use","id":"call1","name":"search_integrations","input":{}}),
                ],
                vec![],
                None,
            ),
            rejection(&format!("{}: {ERROR}.", "prefix".repeat(300))),
            response(
                vec![
                    json!({"type":"thinking","thinking":"why","signature":"recent"}),
                    json!({"type":"tool_use","id":"call2","name":"search_integrations","input":{}}),
                ],
                vec![drop_at(1, 0)],
                Some(vec![drop_at(1, 0), drop_at(1, 1)]),
            ),
            response(vec![text.clone()], vec![], None),
            response(vec![text.clone()], vec![], None),
            rejection(ERROR),
            response(vec![text.clone()], vec![drop_at(3, 0)], None),
            response(vec![text], vec![], None),
        ]
        .into_iter(),
    );
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &Request| replies.lock().unwrap().next().unwrap())
        .expect(8)
        .mount(&server)
        .await;
    let (_tx, rx) = watch::channel(None);
    let turn = executor(&pool, &server, OPUS);
    let tap = test_support::tap(&turn.events, &agent.id).await;
    let prior = turn.token_ratio.get();
    queue(&pool, &agent.id).await;
    turn.execute(agent.clone(), rx.clone()).await.unwrap();
    assert_eq!(turn.token_ratio.get(), prior);
    assert!(!test_support::queued(&tap)
        .iter()
        .any(|p| p["type"] == "agent_provider_error"));
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(
        history.iter().filter(|m| m.role == ChatRole::Tool).count(),
        2
    );
    assert_eq!(
        history
            .iter()
            .filter(|m| m.role == ChatRole::Assistant)
            .count(),
        3
    );
    assert_eq!(
        history
            .iter()
            .flat_map(crate::reasoning::native_thinking_digests)
            .count(),
        3
    );
    assert_eq!(
        db::thinking_exclusions(&pool, &agent.id)
            .await
            .unwrap()
            .len(),
        2
    );
    let effective = turn
        .provider_history(
            &agent.id,
            &history,
            &mut crate::executor::llm_retry::RetryState::default(),
            &mut rx.clone(),
        )
        .await
        .unwrap();
    assert!(
        crate::context::count_history_tokens(&effective)
            < crate::context::count_history_tokens(&history)
    );
    assert_eq!(
        effective
            .iter()
            .flat_map(crate::reasoning::native_thinking_digests)
            .count(),
        1
    );
    queue(&pool, &agent.id).await;
    turn.execute(agent.clone(), rx.clone()).await.unwrap();
    drop(turn);
    pool.close().await;
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    queue(&pool, &agent.id).await;
    let turn = executor(&pool, &server, OPUS);
    turn.execute(agent.clone(), rx.clone()).await.unwrap();
    assert_eq!(
        db::thinking_exclusions(&pool, &agent.id)
            .await
            .unwrap()
            .len(),
        3
    );
    queue(&pool, &agent.id).await;
    turn.execute(agent.clone(), rx).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    for (i, r) in requests.iter().enumerate() {
        let body = r.body_json::<Value>().unwrap();
        assert_eq!(
            body.pointer(CONTROL).unwrap(),
            if i == 2 || i == 6 {
                "drop_block"
            } else {
                "error"
            }
        );
        assert_eq!(
            r.headers["anthropic-beta"],
            format!("{},{BETA}", config::ANTHROPIC_FALLBACK_BETA)
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(body["fallbacks"][0]["model"].is_string());
        assert!(body["max_tokens"].is_number());
        assert!(
            body["messages"][0]["content"][0]["cache_control"].is_object()
                || body["system"][0]["cache_control"].is_object()
        );
        if (1..=2).contains(&i) {
            assert_eq!(body["messages"][1]["content"][0]["signature"], "old");
            assert_eq!(body["messages"][1]["content"][1]["data"], "opaque");
        } else if i >= 3 {
            assert_eq!(body["messages"][1]["content"][0]["id"], "call1");
            assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "call1");
            let first = &body["messages"][3]["content"][0];
            if i == 7 {
                assert_eq!(first["id"], "call2")
            } else {
                assert_eq!(first["signature"], "recent")
            }
        }
    }
    let mut original = requests[1].body_json::<Value>().unwrap();
    *original.pointer_mut(CONTROL).unwrap() = json!("drop_block");
    assert_eq!(original, requests[2].body_json::<Value>().unwrap());
}

#[tokio::test]
async fn binding_rejection_is_terminal_on_recovery_and_ignored_on_other_routes() {
    for (model, custom, message, count) in [
        (OPUS, false, ERROR, 2),
        (OPUS, true, ERROR, 1),
        ("claude-opus-5-5", false, ERROR, 1),
        ("claude-sonnet-5-6", false, "Invalid signature", 1),
    ] {
        let pool = test_support::pool().await;
        let agent = test_support::agent(&pool, "reject").await;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(rejection(message))
            .expect(count)
            .mount(&server)
            .await;
        let turn = executor(&pool, &server, model);
        if custom {
            turn.models_overrides.write().unwrap().insert(
                model.into(),
                config::ModelOverride {
                    endpoint: Some(server.uri()),
                    ..Default::default()
                },
            );
        }
        queue(&pool, &agent.id).await;
        let (_tx, rx) = watch::channel(None);
        let error = turn.execute(agent.clone(), rx).await.unwrap_err();
        assert_eq!(matches!(error, ExecutorError::ThinkingRecovery), count == 2);
        assert!(crate::dispatcher::halt_message_for_error(&error).is_some());
        assert!(db::thinking_exclusions(&pool, &agent.id)
            .await
            .unwrap()
            .is_empty());
        let requests = server.received_requests().await.unwrap();
        let body = requests[0].body_json::<Value>().unwrap();
        assert_eq!(
            body.pointer(CONTROL).is_some(),
            !custom && model != "claude-opus-5-5"
        );
    }
}

#[tokio::test]
async fn stop_or_key_revocation_prevents_the_binding_retry() {
    for stop in [true, false] {
        let pool = test_support::pool().await;
        let agent = test_support::agent(&pool, "cancel").await;
        let server = MockServer::start().await;
        let turn = executor(&pool, &server, OPUS);
        let keys = turn.provider_keys.clone();
        let (tx, rx) = watch::channel(None);
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &Request| {
                if stop {
                    tx.send(Some(InterruptCause::OperatorStop)).unwrap()
                } else {
                    keys.write().unwrap().remove(ProviderName::Anthropic)
                }
                rejection(ERROR)
            })
            .expect(1)
            .mount(&server)
            .await;
        queue(&pool, &agent.id).await;
        let result = turn.execute(agent, rx).await;
        if stop {
            result.unwrap()
        } else {
            assert!(matches!(
                result,
                Err(ExecutorError::MissingProviderKey { .. })
            ))
        }
    }
}

#[tokio::test]
async fn an_in_stream_provider_error_cannot_switch_binding_mode() {
    let pool = test_support::pool().await;
    let agent = test_support::agent(&pool, "in-stream").await;
    let server = MockServer::start().await;
    let turn = executor(&pool, &server, OPUS);
    let body = format!(
        "event: content_block_start\ndata: {}\n\nevent: error\ndata: {}\n\n",
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}}),
        json!({"type":"error","error":{"type":"invalid_request_error","message":ERROR}})
    );
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    queue(&pool, &agent.id).await;
    let (_tx, rx) = watch::channel(None);
    assert!(matches!(
        turn.execute(agent.clone(), rx).await,
        Err(ExecutorError::Llm(_))
    ));
    assert!(db::thinking_exclusions(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn upgrade_keeps_valid_blocks_and_ambiguous_fallback_never_guesses() {
    let pool = test_support::pool().await;
    let agent = test_support::agent(&pool, "upgrade").await;
    let server = MockServer::start().await;
    let text = json!({"type":"text","text":"answer"});
    let model_only = json!({"type":"thinking_dropped","reason":"model_binding_mismatch","path":"messages.1.content.0"});
    let replies = Mutex::new(
        vec![
            response(
                vec![
                    json!({"type":"thinking","thinking":"seed","signature":"keep"}),
                    text.clone(),
                ],
                vec![],
                None,
            ),
            response(vec![text.clone()], vec![], None),
            rejection(ERROR),
            response(
                vec![text.clone()],
                vec![drop_at(1, 0)],
                Some(vec![model_only]),
            ),
            rejection(ERROR),
            response(
                vec![text.clone()],
                vec![drop_at(1, 0), drop_at(99, 9)],
                None,
            ),
            response(vec![text], vec![], None),
        ]
        .into_iter(),
    );
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &Request| replies.lock().unwrap().next().unwrap())
        .expect(7)
        .mount(&server)
        .await;
    let (_tx, rx) = watch::channel(None);
    for model in ["claude-opus-5-5", OPUS, OPUS, OPUS, OPUS] {
        queue(&pool, &agent.id).await;
        executor(&pool, &server, model)
            .execute(agent.clone(), rx.clone())
            .await
            .unwrap();
    }
    for (index, request) in server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .enumerate()
        .skip(1)
    {
        let body = request.body_json::<Value>().unwrap();
        assert_eq!(body["messages"][1]["content"][0]["signature"], "keep");
        assert_eq!(
            body.pointer(CONTROL).unwrap(),
            if matches!(index, 3 | 5) {
                "drop_block"
            } else {
                "error"
            }
        );
    }
    assert!(db::thinking_exclusions(&pool, &agent.id)
        .await
        .unwrap()
        .is_empty());
}

proptest::proptest! {
    #[test]
    fn only_the_http_400_invalid_request_message_can_trigger_recovery(
        code in 399_u16..=403,
        invalid in proptest::bool::ANY,
        marker in proptest::bool::ANY,
        unrelated in ".{0,30}",
    ) {
        let kind = if invalid { "invalid_request_error" } else { "api_error" };
        let message = if marker { ERROR } else { &unrelated };
        let error = genai::Error::HttpError {
            status: reqwest013::StatusCode::from_u16(code).unwrap(),
            canonical_reason: String::new(),
            headers: Default::default(),
            body: json!({"error":{"type":kind,"message":message},"message":ERROR}).to_string(),
        };
        proptest::prop_assert_eq!(mismatch(&error),code==400 && invalid && marker);
    }
}
