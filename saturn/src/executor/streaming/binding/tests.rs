use super::*;
use crate::executor::{ExecutorContext, ExecutorError};
use crate::{interrupt::InterruptCause, test_support};
use genai::chat::{ChatMessage, ChatRole};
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
    for provider in [ProviderName::Anthropic, ProviderName::OpenAI] {
        let mut keys = executor.provider_keys.write().unwrap();
        keys.set(provider, "test-key".into());
    }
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
    let tells_usage = !drops.is_empty();
    answer(blocks, drops, final_report, tells_usage)
}

fn answer(
    blocks: Vec<Value>,
    drops: Vec<Value>,
    final_report: Option<Vec<Value>>,
    tells_usage: bool,
) -> ResponseTemplate {
    let mut body = String::new();
    let mut frame = |event: &str, mut data: Value| {
        data["type"] = json!(event);
        body.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    };
    let mut message = json!({"input_transformations":drops});
    if tells_usage {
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
    let endpoint = || config::ModelOverride {
        endpoint: Some("https://gateway.test/v1/".into()),
        ..Default::default()
    };
    let key = || config::ModelOverride {
        resolved_key: Some("own-key".into()),
        ..Default::default()
    };
    let documented = [
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-mythos-5-1",
        "claude-mythos-5-2",
        "claude-opus-5-5",
        "claude-opus-5-6",
        "claude-sonnet-5-5",
        "claude-sonnet-5-6",
        "claude-haiku-5-5",
    ];
    let every = documented.map(|model| (model, None, ERROR, 2));
    let routes = [
        (OPUS, Some(endpoint()), ERROR, 1),
        (OPUS, Some(key()), ERROR, 2),
        ("claude-haiku-5-5-20260915", None, ERROR, 2),
        ("claude-opus-4-8", None, ERROR, 1),
        ("claude-sonnet-5-6", None, "Invalid signature", 1),
    ];
    for (model, entry, message, count) in every.into_iter().chain(routes) {
        let bound = is_bound(model) && entry.as_ref().is_none_or(|it| it.endpoint.is_none());
        let pool = test_support::pool().await;
        let agent = test_support::agent(&pool, "reject").await;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(rejection(message))
            .expect(count)
            .mount(&server)
            .await;
        let turn = executor(&pool, &server, model);
        if let Some(entry) = entry {
            let mut overrides = turn.models_overrides.write().unwrap();
            overrides.insert(model.into(), entry);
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
        assert_eq!(body.pointer(CONTROL).is_some(), bound, "{model}");
        let sent = requests[0].headers.get("anthropic-beta");
        let mut betas = Vec::new();
        if config::anthropic_wants_refusal_fallback(model) {
            betas.push(config::ANTHROPIC_FALLBACK_BETA);
        }
        betas.extend(bound.then_some(BETA));
        assert_eq!(sent.map_or("", |it| it.to_str().unwrap()), betas.join(","));
    }
}

#[test]
fn only_the_documented_models_bind_their_thinking() {
    for model in BOUND {
        for name in [model, &format!("anthropic::{model}-20261001")] {
            assert!(is_bound(name), "{name}");
        }
        for name in [&format!("{model}0"), &format!("{model}-fast")] {
            assert!(!is_bound(name), "{name}");
        }
    }
    for name in ["claude-opus-5", "claude-sonnet-5", "claude-haiku-4-5", ""] {
        assert!(!is_bound(name), "{name}");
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

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(line);
        Ok(line.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Gets what this thread logs while the guard lives.
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    /// The lines about `agent_id` that say `text`.
    fn lines(&self, agent_id: &str, text: &str) -> Vec<String> {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines = log
            .lines()
            .filter(|it| it.contains(agent_id) && it.contains(text));
        lines.map(str::to_string).collect()
    }
}

/// While an epoch keeps `drop_block`, only its first request says so, and the
/// usage of any request that lost nothing is that of all of it. No other test
/// may reach the warning: a thread without a subscriber would keep it out.
#[tokio::test]
async fn upgrade_keeps_valid_blocks_and_ambiguous_fallback_never_guesses() {
    let (log, _guard) = Log::capture();
    let pool = test_support::pool().await;
    let agent = test_support::agent(&pool, "upgrade").await;
    let server = MockServer::start().await;
    let text = json!({"type":"text","text":"answer"});
    let call = json!({"type":"tool_use","id":"call","name":"search_integrations","input":{}});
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
            response(vec![call], vec![drop_at(1, 0)], Some(vec![model_only])),
            response(vec![text.clone()], vec![], None),
            response(
                vec![text.clone()],
                vec![drop_at(1, 0), drop_at(99, 9)],
                None,
            ),
            answer(vec![text.clone()], vec![], None, true),
            response(vec![text.clone()], vec![drop_at(1, 0)], None),
            response(vec![text], vec![], None),
        ]
        .into_iter(),
    );
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &Request| replies.lock().unwrap().next().unwrap())
        .expect(9)
        .mount(&server)
        .await;
    let (_tx, rx) = watch::channel(None);
    let early = executor(&pool, &server, "claude-opus-5-5");
    let turn = executor(&pool, &server, OPUS);
    let prior = turn.token_ratio.get();
    for (index, turn) in [&early, &turn, &turn, &turn, &turn, &turn, &turn]
        .into_iter()
        .enumerate()
    {
        queue(&pool, &agent.id).await;
        turn.execute(agent.clone(), rx.clone()).await.unwrap();
        // The fifth turn is the first whose usage counts all that was sent.
        assert_eq!(turn.token_ratio.get() == prior, index < 4, "{index}");
    }
    let warned = log.lines(&agent.id, "No verifiable Anthropic prefix drops");
    assert_eq!(warned.len(), 1, "{warned:?}");
    for (index, request) in server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .enumerate()
        .skip(1)
    {
        let body = request.body_json::<Value>().unwrap();
        // Only the last report names the block; until then no 400 comes back.
        let (mode, first) = match index {
            3..=7 => ("drop_block", "keep"),
            8 => ("error", ""),
            _ => ("error", "keep"),
        };
        assert_eq!(body.pointer(CONTROL).unwrap(), mode, "{index}");
        let sent = &body["messages"][1]["content"][0]["signature"];
        assert_eq!(sent.as_str().unwrap_or_default(), first, "{index}");
    }
    let excluded = db::thinking_exclusions(&pool, &agent.id).await.unwrap();
    assert_eq!(excluded.len(), 1);
}

/// The request succeeded, so a report changes nothing but the log.
#[tokio::test]
async fn reasoning_that_openai_leaves_out_is_logged_once() {
    let (log, _guard) = Log::capture();
    let pool = test_support::pool().await;
    let server = MockServer::start().await;
    let (key, codex) = ("gpt-5.6", "openai_resp::gpt-5.6");
    let sign_in = config::ModelOverride {
        endpoint: Some(crate::codex_oauth::BASE_URL.into()),
        account_id: Some("acct-1".into()),
        ..Default::default()
    };
    for (model, reason, is_old, level) in [
        (key, "turn_boundary", false, "DEBUG"),
        (key, "model_mismatch", false, "INFO"),
        (key, "prefix_mismatch", true, "INFO"),
        (key, "prefix_mismatch", false, "ERROR"),
        (codex, "prefix_mismatch", false, "ERROR"),
        (key, "organization_mismatch", false, "ERROR"),
        (key, "end_user_mismatch", false, "ERROR"),
        (key, "something_new", false, "ERROR"),
    ] {
        let agent = test_support::agent(&pool, &format!("{model} {reason} {is_old}")).await;
        let thought = |id: &str| json!({"type":"reasoning", "id":id, "summary":[], "encrypted_content":"opaque-thought"});
        if is_old {
            let thought = genai::chat::ContentPart::from_custom(thought("rs_old"), None);
            let row = ChatMessage::assistant(vec![thought]);
            let row = db::append_history_message(&pool, &agent.id, &row, None, Some("self"));
            row.await.unwrap();
            let sql = "UPDATE agent_history SET created_at = created_at - 60";
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let output = json!([thought("rs_1"),
            {"type":"message", "id":"msg_1", "role":"assistant", "status":"completed",
                "content":[{"type":"output_text", "text":"done", "annotations":[]}]}]);
        let removed = json!([{"type":"reasoning", "id":if is_old { "rs_old" } else { "rs_1" },
            "action":"removed", "reason":reason}]);
        let answer = move |request: &Request| {
            // Nothing is gone before it was sent.
            let is_sent = String::from_utf8_lossy(&request.body).contains("opaque-thought");
            let removed = if is_sent { &removed } else { &json!([]) };
            let end = json!({"type":"response.completed", "response":{"id":"fixture",
                "status":"completed", "model":"gpt-5.6", "output":output,
                "reasoning":{"context":"all_turns"}, "input_transformations":removed}});
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("event: response.completed\ndata: {end}\n\n"))
        };
        server.reset().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(answer)
            .expect(3)
            .mount(&server)
            .await;
        let (_tx, rx) = watch::channel(None);
        for _ in 0..3 {
            let turn = executor(&pool, &server, model);
            let overrides = &turn.models_overrides;
            let entry = (codex.to_string(), sign_in.clone());
            overrides.write().unwrap().extend([entry]);
            queue(&pool, &agent.id).await;
            turn.execute(agent.clone(), rx.clone()).await.unwrap();
        }
        let lines = log.lines(&agent.id, "answered without earlier reasoning");
        let [line] = &lines[..] else {
            panic!("{reason} {lines:?}");
        };
        for part in [level, reason, "removed=1", "all_turns"] {
            assert!(line.contains(part), "{part} {line}");
        }
        let excluded = db::thinking_exclusions(&pool, &agent.id).await.unwrap();
        assert!(excluded.is_empty());
    }
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("opaque-thought"), "{log}");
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
