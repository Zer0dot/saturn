//! Compaction must reach the provider with the same options the turn uses:
//! the refusal fallback classifier models need, and an explicit `max_tokens`
//! (Anthropic counts `input + max_tokens` against the context window, so the
//! adapter's 64K/128K default silently eats the headroom compaction needs).
//! Every attempt must also land exactly one terminal SSE event, and races with
//! edits, interrupts, reverts and renames must never commit a stale summary.

use super::compaction_support::{execute, execute_err, processed, set_executing, window};
use crate::common::{
    agent_row, anthropic_sse, callback_row, create_test_agent, create_test_callback,
    create_test_message, drain, exec, fork, llm_client, llm_requests,
    test_app_with_config_and_state, test_config, test_executor, test_pool, Api, Tap, WAIT_DEADLINE,
};
use axum::http::StatusCode;
use axum::Router;
use genai::chat::{ChatMessage, ChatOptions, ChatRole, MessageContent, ToolCall, ToolResponse};
use saturn::api::AppState;
use saturn::config::ContextConfig;
use saturn::context::{compact_history_in_workspace as compact_history, CompactionError};
use saturn::db;
use saturn::events::{EventBus, SystemEvent};
use saturn::executor::{
    output_budget, provider_chat_options, ExecutorContext, ExecutorError,
    COMPACTION_MAX_OUTPUT_TOKENS, TURN_MAX_OUTPUT_TOKENS,
};
use saturn::interrupt::{signal, InterruptCause};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const MODEL: &str = "claude-fable-5";

fn roomy() -> ContextConfig {
    window(1_000_000, 800_000, 30_000)
}

/// Stand-in options for the `compact_history` pass-through tests; the real
/// builder is pinned by `production_compaction_call_sends_the_builder_it_owns`.
fn compaction_options() -> ChatOptions {
    provider_chat_options("off", None, false, MODEL)
        .with_max_tokens(output_budget(&roomy(), COMPACTION_MAX_OUTPUT_TOKENS))
}

async fn seed_users(pool: &SqlitePool, agent_id: &str, texts: impl IntoIterator<Item = String>) {
    for text in texts {
        db::append_history_message(pool, agent_id, &ChatMessage::user(text), None, Some("user"))
            .await
            .unwrap();
    }
}

/// History with an older prefix beyond the 30k tail budget.
async fn agent_with_history(pool: &SqlitePool) -> String {
    let agent = create_test_agent(pool, "compactee", None).await;
    let filler = "lorem ipsum dolor sit amet ".repeat(1_200);
    seed_users(
        pool,
        &agent.id,
        (0..6).map(|i| format!("{filler} turn {i}")),
    )
    .await;
    agent.id
}

fn historical_turns(n: usize) -> impl Iterator<Item = String> {
    (0..n).map(|turn| format!("{} historical-{turn}", "lorem ".repeat(2_000)))
}

async fn history_entries(pool: &SqlitePool, agent_id: &str) -> Vec<Value> {
    db::get_history_entries(pool, agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap()
}

fn rendered(entries: &[Value]) -> String {
    let rows: Vec<String> = entries.iter().map(Value::to_string).collect();
    rows.join("\n")
}

/// Same row count, different content: an incompatible edit to the oldest row.
async fn edit_oldest(pool: &SqlitePool, agent_id: &str, text: &str) {
    let edited = serde_json::to_string(&ChatMessage::user(text)).unwrap();
    exec(
        pool,
        "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
         (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
        &[&edited, agent_id, agent_id],
    )
    .await;
}

/// The compaction-relevant event names queued on `rx`.
fn compaction_events(rx: &mut broadcast::Receiver<SystemEvent>) -> Vec<String> {
    drain(rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::CompactionStarted { .. } => Some("started".into()),
            SystemEvent::CompactionCompleted { summary_len, .. } => {
                Some(format!("completed:{summary_len}"))
            }
            SystemEvent::CompactionFailed { .. } => Some("failed".into()),
            _ => None,
        })
        .collect()
}

/// Non-streamed Anthropic message.
fn message(content: Value, stop_reason: &str) -> Value {
    let output_tokens = if content == json!([]) { 0 } else { 8 };
    json!({
        "id": "msg_fixture",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": content,
        "stop_reason": stop_reason,
        "usage": {"input_tokens": 12, "output_tokens": output_tokens},
    })
}

fn summary_body() -> Value {
    message(
        json!([{"type": "text", "text": "## Context Summary\nall good"}]),
        "end_turn",
    )
}

/// Classifier decline: HTTP 200, empty content, `stop_reason:"refusal"`.
fn refusal_body() -> Value {
    message(json!([]), "refusal")
}

fn normal_answer_sse() -> String {
    anthropic_sse(&[json!({"type":"text", "text":"normal answer"})], None)
}

async fn anthropic_mock(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

async fn summary_mock(body: Value) -> MockServer {
    anthropic_mock(ResponseTemplate::new(200).set_body_json(body)).await
}

fn persisted_summary_len(history: &[ChatMessage]) -> usize {
    let text = history[0].content.parts()[0].as_text().unwrap();
    text.split_once("\n\n").unwrap().1.strip_suffix("\n\n[tool#/result# are historical records; output bodies omitted; never replay automatically.]").unwrap().len()
}

/// `compact_history` against `server` with the stand-in options.
async fn summarize(
    pool: &SqlitePool,
    agent_id: &str,
    server: &MockServer,
    tail_tokens: usize,
    events: &EventBus,
) -> Result<Vec<ChatMessage>, CompactionError> {
    let archive = tempfile::tempdir().unwrap();
    let client = llm_client(&format!("{}/", server.uri()));
    let options = compaction_options();
    compact_history(
        pool,
        agent_id,
        MODEL,
        &client,
        events,
        tail_tokens,
        &options,
        None,
        None,
        archive.path(),
    )
    .await
}

async fn app() -> (Router, AppState) {
    test_app_with_config_and_state(test_config()).await
}

/// An executor over a state's pool and interrupt map that owns its workspace.
struct TestExecutor {
    ctx: ExecutorContext,
    _workspace: tempfile::TempDir,
}

impl std::ops::Deref for TestExecutor {
    type Target = ExecutorContext;
    fn deref(&self) -> &ExecutorContext {
        &self.ctx
    }
}

impl std::ops::DerefMut for TestExecutor {
    fn deref_mut(&mut self) -> &mut ExecutorContext {
        &mut self.ctx
    }
}

/// High effort and a reported 64K output cap, unless a test overrides them.
fn executor(state: &AppState, model: &str, window: ContextConfig, endpoint: &str) -> TestExecutor {
    let workspace = tempfile::tempdir().unwrap();
    let mut ctx = test_executor(state, model, endpoint);
    ctx.reasoning_effort = Arc::new("high".into());
    ctx.max_output_tokens = Some(64_000);
    ctx.context_config = window;
    ctx.workspace_dir = Some(workspace.path().to_path_buf());
    TestExecutor {
        ctx,
        _workspace: workspace,
    }
}

/// Executor whose provider calls hit `server`, with a low enough threshold
/// that any history trips compaction.
fn executor_against(state: &AppState, server: &MockServer) -> TestExecutor {
    let endpoint = format!("{}/", server.uri());
    executor(state, MODEL, window(100_000, 1_000, 100), &endpoint)
}

/// Registers `agent_id`'s interrupt channel the way the dispatcher does.
fn register(state: &AppState, agent_id: &str) -> watch::Receiver<Option<InterruptCause>> {
    let (tx, rx) = watch::channel(None);
    let mut map = state.interrupt_map.lock().unwrap();
    map.insert(agent_id.to_string(), tx.into());
    rx
}

/// Runs a turn in the background, then idles the agent as the dispatcher does.
fn spawn_turn(
    ctx: TestExecutor,
    agent: db::Agent,
    interrupt_rx: watch::Receiver<Option<InterruptCause>>,
) -> JoinHandle<Result<(), ExecutorError>> {
    tokio::spawn(async move {
        let result = ctx.execute(agent.clone(), interrupt_rx).await;
        db::transition_turn_end_to_idle(&ctx.pool, &agent.id)
            .await
            .unwrap();
        result
    })
}

type Attempts = Arc<Mutex<Vec<String>>>;

/// Provider that reports each request's attempt number on arrival, answers
/// 100 ms later, and summarizes as `append=..; edit=..; attempt=N`.
async fn racing_server() -> (MockServer, mpsc::UnboundedReceiver<usize>, Attempts) {
    let server = MockServer::start().await;
    let (started, rx) = mpsc::unbounded_channel();
    let attempts = Attempts::default();
    let seen = attempts.clone();
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body = String::from_utf8_lossy(&request.body).into_owned();
            let attempt = {
                let mut seen = seen.lock().unwrap();
                seen.push(body.clone());
                seen.len()
            };
            started.send(attempt).unwrap();
            let reply = ResponseTemplate::new(200).set_delay(Duration::from_millis(100));
            let parsed: Value = serde_json::from_str(&body).unwrap();
            if parsed["stream"] == true {
                return reply
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(normal_answer_sse());
            }
            let text = format!(
                "## Context Summary\nappend={}; edit={}; attempt={attempt}",
                body.contains("APPENDED-DURING-COMPACTION"),
                body.contains("EDITED-SAME-ROW-COUNT"),
            );
            reply.set_body_json(message(json!([{"type": "text", "text": text}]), "end_turn"))
        })
        .mount(&server)
        .await;
    (server, rx, attempts)
}

/// An executing turn on [`agent_with_history`] with `queued` in its inbox;
/// its pre-turn summary is the racing server's first request.
struct LiveTurn {
    api: Api,
    state: AppState,
    agent_id: String,
    /// History seqs captured before the turn started.
    seqs: Vec<i64>,
    message: db::Message,
    turn: JoinHandle<Result<(), ExecutorError>>,
    started: mpsc::UnboundedReceiver<usize>,
    attempts: Attempts,
    _server: MockServer,
}

async fn live_turn(queued: &str) -> LiveTurn {
    let (server, started, attempts) = racing_server().await;
    let (app, state) = app().await;
    let api = Api::login(&app, "editor").await;
    let agent_id = agent_with_history(&state.pool).await;
    let agent = agent_row(&state.pool, &agent_id).await;
    let seqs = history_entries(&state.pool, &agent_id)
        .await
        .iter()
        .map(|entry| entry["seq"].as_i64().unwrap())
        .collect();
    let message = create_test_message(&state.pool, &agent_id, queued).await;
    set_executing(&state.pool, &agent_id).await;
    let ctx = executor_against(&state, &server);
    let interrupt_rx = register(&state, &agent_id);
    LiveTurn {
        turn: spawn_turn(ctx, agent, interrupt_rx),
        api,
        state,
        agent_id,
        seqs,
        message,
        started,
        attempts,
        _server: server,
    }
}

#[tokio::test]
async fn a_fork_past_its_snapshot_bound_keeps_a_verbatim_tail() {
    // Whole-replace is forced only while inherited rows exist, because the
    // split index can't map across them. A fork whose bound compaction already
    // cleared owns every row, so degrading it to whole-replace would burn its
    // recent context on every later compaction.
    let pool = &test_pool().await;
    let parent = create_test_agent(pool, "bound-parent", None).await;
    let fork = fork(pool, "bound-fork", &parent, None).await;
    let filler = "lorem ipsum dolor sit amet ".repeat(400);
    for i in 0..6 {
        let m = ChatMessage::user(format!("{filler} turn {i}"));
        db::append_history_message(pool, &fork.id, &m, None, Some("self"))
            .await
            .unwrap();
    }

    let server = summary_mock(summary_body()).await;
    let after = summarize(pool, &fork.id, &server, 3_000, &EventBus::channel(64).0)
        .await
        .expect("compacts");

    assert!(
        after.len() > 1,
        "summary + tail expected, got whole-replace: {after:?}"
    );
    assert!(
        format!("{:?}", after.last().unwrap()).contains("turn 5"),
        "the newest row must survive verbatim: {after:?}"
    );

    let requests = llm_requests(&server).await;
    let [body] = &requests[..] else {
        panic!("compaction should issue exactly one call: {requests:?}");
    };
    assert_eq!(body["fallbacks"][0]["model"], "claude-opus-4-8", "{body}");
    assert_eq!(body["max_tokens"], COMPACTION_MAX_OUTPUT_TOKENS, "{body}");
    assert_eq!(body["thinking"]["type"], "adaptive", "{body}");
}

#[tokio::test]
async fn production_compaction_call_sends_the_builder_it_owns() {
    // Locks the real builder end to end: swapping the production call or its
    // body to default options must fail here.
    let (_, state) = app().await;
    let agent_id = agent_with_history(&state.pool).await;
    let server = summary_mock(summary_body()).await;
    let ctx = executor(&state, MODEL, roomy(), &format!("{}/", server.uri()));

    ctx.compact(&agent_id, 500_000, None)
        .await
        .expect("summary response compacts");

    let requests = llm_requests(&server).await;
    let [body] = &requests[..] else {
        panic!("compaction should issue exactly one call: {requests:?}");
    };
    assert_eq!(
        body["fallbacks"][0]["model"], "claude-opus-4-8",
        "classifier models must carry the server-side fallback: {body}"
    );
    assert_eq!(
        body["max_tokens"], COMPACTION_MAX_OUTPUT_TOKENS,
        "output reservation must be explicit and small, not the adapter default"
    );
    assert_eq!(body["thinking"]["type"], "adaptive", "{body}");
    // Effort "off" keeps genai from deriving a legacy budget_tokens.
    assert!(body.get("output_config").is_none(), "got {body}");
}

#[tokio::test]
async fn classifier_decline_reports_refusal_not_empty_summary() {
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = summary_mock(refusal_body()).await;

    let err = summarize(&pool, &agent_id, &server, 30_000, &EventBus::channel(64).0)
        .await
        .expect_err("a decline is a failure, not an empty summary");

    assert!(
        matches!(err, CompactionError::Refusal { ref model } if model == MODEL),
        "decline must be distinguishable from a textless completion; got {err:?}"
    );
}

#[tokio::test]
async fn every_attempt_emits_exactly_one_terminal_event() {
    let pool = &test_pool().await;
    let (events, mut rx) = EventBus::channel(64);

    let agent_id = agent_with_history(pool).await;
    let ok_server = summary_mock(summary_body()).await;
    let compacted = summarize(pool, &agent_id, &ok_server, 30_000, &events)
        .await
        .unwrap();
    assert_eq!(
        compaction_events(&mut rx),
        vec![format!("completed:{}", persisted_summary_len(&compacted))],
        "a successful compaction reports the summary it wrote"
    );

    // An agent with no history is a no-op, not a failure, but it must still
    // close out the attempt or the visualizer's ring never clears.
    let empty = create_test_agent(pool, "empty", None).await;
    let noop_server = summary_mock(summary_body()).await;
    summarize(pool, &empty.id, &noop_server, 30_000, &events)
        .await
        .unwrap();
    assert_eq!(
        compaction_events(&mut rx),
        vec!["completed:0".to_string()],
        "a no-op attempt still terminates"
    );
    assert_eq!(
        noop_server.received_requests().await.unwrap().len(),
        0,
        "empty history must not spend an LLM call"
    );
}

#[tokio::test]
async fn unusable_summaries_are_refused_rather_than_committed() {
    // Committing either would delete the rows the summary never covered.
    for (why, pointer, value) in [
        ("truncated", "/stop_reason", "max_tokens"),
        // genai keeps whitespace-only text blocks, so `Some("\n")` reaches us.
        ("blank", "/content/0/text", "   \n  "),
    ] {
        let pool = &test_pool().await;
        let agent_id = agent_with_history(pool).await;
        let before = db::get_history_messages(pool, &agent_id).await.unwrap();
        let mut body = summary_body();
        *body.pointer_mut(pointer).unwrap() = json!(value);
        let server = summary_mock(body).await;

        let err = summarize(pool, &agent_id, &server, 30_000, &EventBus::channel(64).0)
            .await
            .expect_err(why);

        // The halt message is the operator's only signal: it must name the
        // budget actually sent, not a knob that may have had no part in it.
        let reserved = compaction_options().max_tokens.expect("anthropic reserves");
        let accepted = match why {
            "truncated" => {
                matches!(err, CompactionError::Truncated { .. })
                    && err.to_string().contains(&reserved.to_string())
            }
            _ => matches!(err, CompactionError::NoSummary),
        };
        assert!(accepted, "{why}: got {err:?}: {err}");
        let after = db::get_history_messages(pool, &agent_id).await.unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 4, "{why}");
        assert_eq!(
            after.len(),
            before.len() + 1,
            "{why}: one retry notice, no committed summary"
        );
        assert_eq!(
            serde_json::to_value(&after[..before.len()]).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "{why}: history must survive intact"
        );
        assert_eq!(after.last().unwrap().role, ChatRole::System, "{why}");
    }
}

#[tokio::test]
async fn compact_emits_started_then_exactly_one_terminal_event() {
    // The pair is owned by this method so no phase can emit one without the
    // other; a failed attempt that only emits `started` latches the ring.
    let (_, state) = app().await;
    let agent_id = agent_with_history(&state.pool).await;
    let mut rx = state.events.subscribe();

    let server = summary_mock(refusal_body()).await;
    let ctx = executor_against(&state, &server);
    ctx.compact(&agent_id, 50_000, None)
        .await
        .expect_err("refusal");
    assert_eq!(compaction_events(&mut rx), ["started", "failed"]);

    let ok_server = summary_mock(summary_body()).await;
    let ok_ctx = executor_against(&state, &ok_server);
    let compacted = ok_ctx
        .compact(&agent_id, 50_000, None)
        .await
        .expect("summary");
    assert_eq!(
        compaction_events(&mut rx),
        [
            "started".to_string(),
            format!("completed:{}", persisted_summary_len(&compacted))
        ]
    );
}

/// `pre_turn_compaction` of a six-row history against `response`.
async fn pre_turn_compaction(response: ResponseTemplate) -> (ExecutorError, MockServer) {
    let (_, state) = app().await;
    let agent_id = agent_with_history(&state.pool).await;
    let server = anthropic_mock(response).await;
    let ctx = executor_against(&state, &server);
    let history = db::get_history_messages(&state.pool, &agent_id)
        .await
        .unwrap();
    let error = ctx
        .pre_turn_compaction(&agent_id, history, 50_000, None)
        .await
        .expect_err("a failed compaction halts the turn");
    (error, server)
}

#[tokio::test]
async fn a_terminal_compaction_failure_halts_the_turn() {
    // Returning Ok(history) here marches the agent into the window wall.
    let refusal = ResponseTemplate::new(200).set_body_json(refusal_body());
    let (err, _server) = pre_turn_compaction(refusal).await;
    assert!(matches!(err, ExecutorError::Compaction(_)), "got {err:?}");
}

#[tokio::test]
async fn exhausted_transient_compaction_failure_halts_after_four_attempts() {
    // A 503 clears on its own; halting on the first would strand the agent.
    let (err, server) = pre_turn_compaction(ResponseTemplate::new(503)).await;
    assert!(
        matches!(err, ExecutorError::Compaction(CompactionError::Llm(_))),
        "got {err:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn output_reservations_follow_cap_user_limit_and_window_precedence() {
    let (_, state) = app().await;
    let (haiku, kimi) = ("claude-haiku-4-5", "openai::kimi-k2.6");
    let defaults = saturn::config::Config::default().context;
    // Literals, not the constants: asserting a constant against itself would
    // survive the turn and compaction budgets being swapped.
    for (why, model, window, reported, user, want) in [
        (
            "turn and compaction use their own budgets",
            MODEL,
            roomy(),
            Some(64_000),
            None,
            (Some(64_000), Some(32_000)),
        ),
        // A guessed value can exceed a provider's own output cap (DeepSeek 400s).
        (
            "non-Anthropic without a known cap reserves nothing",
            kimi,
            roomy(),
            None,
            None,
            (None, None),
        ),
        (
            "non-Anthropic reserves only its known cap",
            kimi,
            roomy(),
            Some(16_000),
            None,
            (Some(16_000), Some(16_000)),
        ),
        // Discovery is async; dropping the reservation until it lands hands
        // the window back to the adapter's 64K/128K default.
        (
            "an undiscovered cap keeps the reservation",
            MODEL,
            roomy(),
            None,
            None,
            (Some(64_000), Some(32_000)),
        ),
        (
            "never above the model's own output cap",
            MODEL,
            roomy(),
            Some(8_192),
            None,
            (Some(8_192), Some(8_192)),
        ),
        // A threshold too close to the window silently shortens every reply.
        (
            "shipped defaults fund the full turn ceiling",
            "claude-opus-4-8",
            defaults,
            Some(128_000),
            None,
            (Some(64_000), Some(32_000)),
        ),
        (
            "compaction keeps its own budget under a small user limit",
            MODEL,
            roomy(),
            Some(64_000),
            Some(4_000),
            (Some(4_000), Some(32_000)),
        ),
        (
            "a user limit never exceeds the reported cap",
            haiku,
            roomy(),
            Some(64_000),
            Some(100_000),
            (Some(64_000), Some(32_000)),
        ),
    ] {
        let mut ctx = executor(&state, model, window, "http://127.0.0.1:1/");
        ctx.max_output_tokens = reported;
        ctx.max_output_override = user;
        let turn = ctx.chat_options(TURN_MAX_OUTPUT_TOKENS).max_tokens;
        let compaction = ctx.compaction_chat_options().max_tokens;
        assert_eq!((turn, compaction), want, "{why}");
    }

    // Pre-effort models get a genai-derived 24K `thinking.budget_tokens` at
    // high effort; Anthropic rejects a `max_tokens` at or under it.
    let tight = window(100_000, 90_000, 5_000);
    let mut ctx = executor(&state, haiku, tight, "http://127.0.0.1:1/");
    ctx.max_output_tokens = Some(64_000);
    let turn = ctx.chat_options(TURN_MAX_OUTPUT_TOKENS).max_tokens;
    assert!(
        turn.is_some_and(|reserved| reserved > 24_000),
        "a tight window must raise the turn above the legacy budget, got {turn:?}"
    );
}

#[tokio::test]
async fn the_codex_backend_never_gets_an_output_limit() {
    let (_, state) = app().await;
    let model = "openai_resp::gpt-5.6";
    let mut ctx = executor(&state, model, roomy(), "http://127.0.0.1:1/");
    ctx.max_output_override = Some(16_000);
    ctx.models_overrides.write().unwrap().insert(
        model.into(),
        saturn::config::ModelOverride {
            endpoint: Some(saturn::codex_oauth::BASE_URL.into()),
            ..Default::default()
        },
    );
    let turn = ctx.chat_options(TURN_MAX_OUTPUT_TOKENS);
    assert_eq!(turn.max_tokens, None);
}

#[test]
fn output_budget_clamps_to_window_headroom() {
    let budget = |window: &ContextConfig| output_budget(window, COMPACTION_MAX_OUTPUT_TOKENS);
    assert_eq!(
        budget(&roomy()),
        COMPACTION_MAX_OUTPUT_TOKENS,
        "roomy window: the ceiling wins"
    );
    // Past the headroom the threshold guarantees, `input + max_tokens`
    // overshoots the window.
    assert_eq!(budget(&window(32_000, 28_000, 4_000)), 4_000);
    assert_eq!(
        budget(&window(8_000, 8_000, 1_000)),
        1_024,
        "a degenerate config still leaves room for an error notice"
    );
}

#[test]
fn discovered_windows_fund_the_output_ceiling_without_gutting_history() {
    use saturn::config::discovered_threshold;
    let ceiling = TURN_MAX_OUTPUT_TOKENS as usize;
    // Big windows keep the 80% rule; 200K-class windows widen to fund 64K.
    assert_eq!(discovered_threshold(1_000_000), 800_000);
    assert_eq!(discovered_threshold(200_000), 200_000 - ceiling);
    for max in [64_000, 100_000, 200_000, 400_000, 1_000_000] {
        let t = discovered_threshold(max);
        assert!(t < max, "threshold must stay under the window for {max}");
        assert!(t >= max / 2, "never trade away half the window for {max}");
    }
}

#[test]
fn thin_headroom_leaves_a_reported_cap_to_the_provider_default() {
    use saturn::executor::{output_reservation, OutputLimits, OutputPurpose};
    let limits = |context: &ContextConfig| {
        output_reservation(
            &OutputLimits {
                model: "gemini::gemini-3.7-flash",
                context,
                reported: Some(65_536),
                user: None,
                effort: "off",
                codex: false,
            },
            OutputPurpose::Turn,
            TURN_MAX_OUTPUT_TOKENS,
        )
    };
    assert_eq!(limits(&roomy()), Some(65_536));
    assert_eq!(
        limits(&window(1_000_000, 990_000, 30_000)),
        None,
        "1K-ish replies would truncate"
    );
}

#[tokio::test]
async fn incompatible_history_edits_reload_and_resummarize_in_the_same_call() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent_id = create_test_agent(pool, "race normal parts", None).await.id;
    // Aggregate pressure without any single part reaching the excerpt boundary.
    let part = "lorem ipsum dolor sit amet ".repeat(100);
    seed_users(pool, &agent_id, vec![part; 72]).await;
    let (server, mut started, attempts) = racing_server().await;
    let mut ctx = executor_against(&state, &server);
    ctx.context_config.compact_tail_tokens = 30_000;
    let compact = tokio::spawn({
        let agent_id = agent_id.clone();
        async move { ctx.compact(&agent_id, 50_000, None).await }
    });

    assert_eq!(started.recv().await, Some(1));
    for (attempt, text) in [(2, "EDITED-SAME-ROW-COUNT"), (3, "EDITED-AGAIN")] {
        edit_oldest(pool, &agent_id, text).await;
        assert_eq!(started.recv().await, Some(attempt));
    }

    let compacted = compact
        .await
        .unwrap()
        .expect("third fresh snapshot commits");
    let bodies = attempts.lock().unwrap();
    assert_eq!(bodies.len(), 3, "bounded attempts occur inside one call");
    assert!(bodies[1].contains("EDITED-SAME-ROW-COUNT"));
    assert!(bodies[2].contains("EDITED-AGAIN"));
    let result = format!("{compacted:?}");
    assert!(result.contains("attempt=3"), "{result}");
}

#[tokio::test]
async fn repeated_history_races_exhaust_with_observable_bounded_diagnostic() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent_id = agent_with_history(pool).await;
    let (server, mut started, attempts) = racing_server().await;
    let ctx = executor_against(&state, &server);
    let compact = tokio::spawn({
        let agent_id = agent_id.clone();
        async move { ctx.compact(&agent_id, 50_000, None).await }
    });

    for attempt in 1..=4 {
        assert_eq!(started.recv().await, Some(attempt));
        edit_oldest(pool, &agent_id, &format!("race-{attempt}")).await;
    }

    let error = compact.await.unwrap().expect_err("four races exhaust");
    assert!(matches!(
        error,
        CompactionError::HistoryRaceExhausted { attempts: 4, .. }
    ));
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("exhausted 4 same-turn attempts"));
    assert!(
        !diagnostic.contains("race-"),
        "diagnostic leaked history: {diagnostic}"
    );
    assert_eq!(attempts.lock().unwrap().len(), 4);
    let history = db::get_history_messages(pool, &agent_id).await.unwrap();
    let rendered = format!("{history:?}");
    assert!(rendered.contains("race-4"), "{rendered}");
    assert!(!rendered.contains("race-1"), "{rendered}");
}

#[tokio::test]
async fn message_edit_revert_cancels_compaction_before_history_seqs_move() {
    let mut live = live_turn("queued turn").await;
    let pool = &live.state.pool;

    assert_eq!(live.started.recv().await, Some(1));
    let revert = json!({"from_seq": live.seqs[4]});
    live.api
        .post(&format!("/api/v1/agents/{}/revert", live.agent_id), revert)
        .await
        .ok();
    live.turn
        .await
        .unwrap()
        .expect("stop is a normal interrupted turn");
    assert_eq!(
        live.attempts.lock().unwrap().len(),
        1,
        "only the canceled summarizer ran; no normal provider request followed"
    );

    let remaining = history_entries(pool, &live.agent_id).await;
    assert_eq!(
        remaining.len(),
        4,
        "revert cut uses the original stable seq"
    );
    let rendered = rendered(&remaining);
    assert!(rendered.contains("turn 0"), "{rendered}");
    assert!(!rendered.contains("turn 4"), "{rendered}");
    assert!(!rendered.contains("queued turn"), "{rendered}");
    assert_eq!(
        agent_row(pool, &live.agent_id).await.status,
        db::AgentStatus::Idle
    );
}

#[tokio::test]
async fn model_change_and_termination_beat_compaction_commit() {
    for cause in [InterruptCause::ModelChanged, InterruptCause::Terminated] {
        let (_, state) = app().await;
        let pool = &state.pool;
        let agent_id = agent_with_history(pool).await;
        let (server, mut started, attempts) = racing_server().await;
        let ctx = executor_against(&state, &server);
        let mut rx = register(&state, &agent_id);
        let task = tokio::spawn({
            let agent_id = agent_id.clone();
            async move { ctx.compact(&agent_id, 50_000, Some(&mut rx)).await }
        });

        assert_eq!(started.recv().await, Some(1));
        signal(&state.interrupt_map, &agent_id, cause);
        let error = task
            .await
            .unwrap()
            .expect_err("interrupt cancels compaction");
        assert!(
            matches!(error, CompactionError::Interrupted { cause: got } if got == cause),
            "{cause:?}: {error:?}"
        );
        assert_eq!(attempts.lock().unwrap().len(), 1, "{cause:?}");
        let history = db::get_history_messages(pool, &agent_id).await.unwrap();
        assert_eq!(
            history.len(),
            6,
            "{cause:?}: interrupted compaction commits nothing"
        );
        assert!(
            !format!("{history:?}").contains("Context Summary"),
            "{cause:?}"
        );
    }
}

#[tokio::test]
async fn provider_projection_row_count_is_not_treated_as_a_history_race() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "projection-count", None).await;
    seed_users(pool, &agent.id, ["lorem ".repeat(8_000)]).await;
    let missing_result = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
        call_id: "missing-result".into(),
        fn_name: "bash".into(),
        fn_arguments: json!({}),
        thought_signatures: None,
    }]));
    db::append_history_message(pool, &agent.id, &missing_result, None, Some("self"))
        .await
        .unwrap();

    let server = summary_mock(summary_body()).await;
    let mut ctx = executor_against(&state, &server);
    ctx.context_config.compact_tail_tokens = 30_000;
    let compacted = ctx
        .compact(&agent.id, 50_000, None)
        .await
        .expect("synthetic provider repair must not alter the DB revision");
    assert_eq!(compacted.len(), 3);
    assert_eq!(compacted.last().unwrap().role, ChatRole::User);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn executor_retries_incompatible_edit_before_its_normal_provider_request() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "same-turn-retry", None).await;
    seed_users(pool, &agent.id, historical_turns(36)).await;
    let message = create_test_message(pool, &agent.id, "ONLY-QUEUED-MESSAGE").await;
    let (server, mut started, attempts) = racing_server().await;
    let endpoint = format!("{}/", server.uri());
    let mut ctx = executor(&state, MODEL, window(100_000, 50_000, 5_000), &endpoint);
    ctx.max_output_tokens = Some(16_000);
    let (_tx, rx) = watch::channel(None);
    let turn = tokio::spawn(async move { ctx.execute(agent, rx).await });

    assert_eq!(started.recv().await, Some(1));
    edit_oldest(pool, &message.to_agent, "EDITED-SAME-ROW-COUNT").await;
    assert_eq!(
        started.recv().await,
        Some(2),
        "fresh summary retry is same turn"
    );
    assert_eq!(
        started.recv().await,
        Some(3),
        "normal request follows the retry"
    );
    turn.await.unwrap().expect("one executor turn succeeds");

    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(
        bodies.len(),
        3,
        "one stale summary, one fresh summary, one turn"
    );
    assert!(
        bodies[1].contains("EDITED-SAME-ROW-COUNT") && bodies[2].contains("edit=true; attempt=2"),
        "normal provider request omitted the incompatible edit: {}",
        bodies[2]
    );
    assert!(bodies[2].contains("ONLY-QUEUED-MESSAGE"));
    assert!(processed(pool, &message.id).await);
}

/// Provider that holds the first summary until the test releases it; every
/// other summary and streamed turn answers at once.
struct GatedSummaryProvider {
    endpoint: String,
    requests: Arc<Mutex<Vec<Value>>>,
    started: tokio::sync::oneshot::Receiver<tokio::sync::oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl GatedSummaryProvider {
    async fn start() -> Self {
        use axum::response::IntoResponse;
        use tokio::sync::oneshot;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started) = oneshot::channel();
        let first_summary = Arc::new(Mutex::new(Some(started_tx)));
        let router = Router::new().fallback({
            let requests = requests.clone();
            move |axum::Json(body): axum::Json<Value>| {
                let stream = body["stream"] == true;
                requests.lock().unwrap().push(body);
                let gate = if stream {
                    None
                } else {
                    first_summary.lock().unwrap().take()
                };
                async move {
                    if stream {
                        return ([("content-type", "text/event-stream")], normal_answer_sse())
                            .into_response();
                    }
                    if let Some(gate) = gate {
                        let (release, wait) = oneshot::channel();
                        let _ = gate.send(release);
                        let _ = wait.await;
                    }
                    axum::Json(summary_body()).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            endpoint,
            requests,
            started,
            task,
        }
    }

    async fn wait_for_summary(
        &mut self,
        turn: impl std::future::Future,
    ) -> tokio::sync::oneshot::Sender<()> {
        tokio::time::timeout(WAIT_DEADLINE, async {
            tokio::select! {
                release = &mut self.started => release.expect("fake provider started the summary"),
                _ = turn => panic!("turn ended without requesting a summary"),
            }
        })
        .await
        .expect("turn did not request a summary before the deadline")
    }
}

impl Drop for GatedSummaryProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn priority_during_pre_turn_compaction_preserves_the_summary_for_the_next_turn() {
    priority_during_compaction_runs_next(false).await;
}

#[tokio::test]
async fn priority_during_mid_turn_compaction_preserves_the_summary_for_the_next_turn() {
    priority_during_compaction_runs_next(true).await;
}

async fn priority_during_compaction_runs_next(mid_turn: bool) {
    const URGENT: &str = "urgent next turn";
    let mut provider = GatedSummaryProvider::start().await;
    let (app, state) = app().await;
    let api = Api::login(&app, "priority-editor").await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "priority-compact", None).await;
    let agent_id = &agent.id;
    // Keep the threshold above the standing tool schemas after compaction.
    seed_users(pool, agent_id, vec!["word! ".repeat(1_000); 32]).await;
    let history = db::get_history_messages(pool, agent_id).await.unwrap();
    let history_tokens = saturn::context::count_history_tokens(&history);
    let ordinary = create_test_message(pool, agent_id, "current ordinary turn").await;
    let claim = db::claim_idle_agent_messages(pool, agent_id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();
    // Mid-turn, the history fits but the current input pushes it over.
    let threshold = history_tokens + usize::from(mid_turn);
    let ctx = executor(
        &state,
        MODEL,
        window(300_000, threshold, 1_000),
        &provider.endpoint,
    );
    let mut events = state.events.subscribe();
    let interrupt_rx = register(&state, agent_id);
    let observed = interrupt_rx.clone();
    let turn = ctx.execute_claimed(agent.clone(), interrupt_rx, claim);
    tokio::pin!(turn);

    let release = provider.wait_for_summary(&mut turn).await;
    let entries = history_entries(pool, agent_id).await;
    assert_eq!(
        entries
            .iter()
            .any(|row| row["message_id"] == ordinary.id.as_str()),
        mid_turn,
        "the ordinary message is persisted before summarizing only in mid-turn compaction"
    );
    let priority_id = api
        .post(
            &format!("/api/v1/agents/{agent_id}/priority"),
            json!({"payload": URGENT}),
        )
        .await
        .is(StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(*observed.borrow(), Some(InterruptCause::PriorityMessage));
    // Give the turn a poll with priority latched while the provider is still
    // blocked. The response and the control signal cannot race each other.
    assert!(futures::poll!(&mut turn).is_pending());
    release.send(()).unwrap();
    tokio::time::timeout(WAIT_DEADLINE, turn)
        .await
        .unwrap()
        .expect("priority ends the old turn normally after the summary commits");

    let entries = history_entries(pool, agent_id).await;
    let summaries = entries
        .iter()
        .filter(|row| row["origin"] == "compaction")
        .count();
    assert_eq!(summaries, 1);
    let compacted = db::get_history_messages(pool, agent_id).await.unwrap();
    assert_eq!(
        compaction_events(&mut events),
        [
            "started".to_string(),
            format!("completed:{}", persisted_summary_len(&compacted))
        ]
    );
    assert_eq!(
        provider.requests.lock().unwrap().len(),
        1,
        "no stale ordinary provider request"
    );
    assert_eq!(
        processed(pool, &ordinary.id).await,
        mid_turn,
        "only the mid-turn ordinary input was delivered; pre-turn work remains queued"
    );
    let priority = db::get_message(pool, &priority_id).await.unwrap().unwrap();
    assert_eq!(priority.urgency, db::Urgency::Priority);
    assert!(!priority.processed, "priority is queued for the next turn");

    assert!(db::transition_turn_end_to_idle(pool, agent_id)
        .await
        .unwrap());
    let claim = db::claim_idle_agent_messages(pool, agent_id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.messages().len(), 1);
    assert_eq!(claim.messages()[0].id, priority_id);
    let rx = register(&state, agent_id);
    tokio::time::timeout(WAIT_DEADLINE, ctx.execute_claimed(agent.clone(), rx, claim))
        .await
        .unwrap()
        .expect("the next turn answers the priority message");

    assert!(processed(pool, &priority_id).await);
    let acknowledged = drain(&mut events)
        .iter()
        .filter(
            |event| matches!(event, SystemEvent::MessageProcessed { id, .. } if id == &priority_id),
        )
        .count();
    assert_eq!(acknowledged, 1);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "exactly one summary and one streamed turn"
    );
    assert_eq!(requests[1]["stream"], true);
    assert_eq!(
        requests[1]["messages"].to_string().matches(URGENT).count(),
        1
    );
}

#[tokio::test]
async fn operator_stop_cancels_summary_while_priority_is_latched() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent_id = agent_with_history(pool).await;
    let before = history_entries(pool, &agent_id).await;
    let mut provider = GatedSummaryProvider::start().await;
    let ctx = executor(&state, MODEL, roomy(), &provider.endpoint);
    let mut rx = register(&state, &agent_id);
    let compact = ctx.compact(&agent_id, 50_000, Some(&mut rx));
    tokio::pin!(compact);

    let blocked = provider.wait_for_summary(&mut compact).await;
    signal(
        &state.interrupt_map,
        &agent_id,
        InterruptCause::PriorityMessage,
    );
    assert!(
        futures::poll!(&mut compact).is_pending(),
        "priority cannot end compaction"
    );
    signal(
        &state.interrupt_map,
        &agent_id,
        InterruptCause::OperatorStop,
    );
    let error = tokio::time::timeout(WAIT_DEADLINE, compact)
        .await
        .expect("operator stop must end compaction without waiting for the provider")
        .expect_err("operator stop cannot commit a summary");
    assert!(matches!(
        error,
        CompactionError::Interrupted {
            cause: InterruptCause::OperatorStop
        }
    ));
    assert_eq!(history_entries(pool, &agent_id).await, before);
    drop(blocked);
}

#[tokio::test]
async fn stop_at_post_turn_cleanup_does_not_acknowledge_the_answered_message_twice() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "stop-at-ack", None).await;
    let message = create_test_message(pool, &agent.id, "answer once").await;
    let claim = db::claim_idle_agent_messages(pool, &agent.id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();
    let provider = GatedSummaryProvider::start().await;
    let ctx = executor(&state, MODEL, roomy(), &provider.endpoint);
    let mut rx = state.events.subscribe();
    let (stop, interrupt_rx) = watch::channel(None);
    // The single fixture connection signals as the non-cancellable ACK is written.
    pool.acquire()
        .await
        .unwrap()
        .lock_handle()
        .await
        .unwrap()
        .set_update_hook(move |row| {
            if row.table == "messages" {
                stop.send_replace(Some(InterruptCause::OperatorStop));
            }
        });
    ctx.execute_claimed(agent, interrupt_rx, claim)
        .await
        .unwrap();
    let events = drain(&mut rx);
    assert!(events.iter().any(
        |ev| matches!(ev, SystemEvent::AgentInterrupted { cause, .. } if cause == "operator_stop")
    ));
    let acknowledged = events
        .iter()
        .filter(|ev| matches!(ev, SystemEvent::MessageProcessed { id, .. } if *id == message.id))
        .count();
    assert_eq!(acknowledged, 1);
}

#[tokio::test]
async fn model_put_during_compaction_cancels_the_old_model_turn() {
    let mut live = live_turn("retry on new model").await;
    let pool = &live.state.pool;

    assert_eq!(live.started.recv().await, Some(1));
    let uri = format!("/api/v1/agents/{}", live.agent_id);
    live.api
        .put(&uri, json!({"model":"claude-sonnet-4-6"}))
        .await
        .ok();
    live.turn
        .await
        .unwrap()
        .expect("model change is a resumable interrupt");

    assert_eq!(
        live.attempts.lock().unwrap().len(),
        1,
        "no old-model turn request"
    );
    let current = agent_row(pool, &live.agent_id).await;
    assert_eq!(current.model.as_deref(), Some("claude-sonnet-4-6"));
    assert!(!processed(pool, &live.message.id).await);
    let history = db::get_history_messages(pool, &live.agent_id)
        .await
        .unwrap();
    assert!(!format!("{history:?}").contains("Context Summary"));
}

#[tokio::test]
async fn model_put_queued_first_linearizes_before_compaction_registration() {
    let (app, state) = app().await;
    let api = Api::login(&app, "boundary-model-editor").await;
    let agent = create_test_agent(&state.pool, "boundary-model", None).await;
    set_executing(&state.pool, &agent.id).await;
    let mut interrupt_rx = register(&state, &agent.id);

    let boundary = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id)
        .await
        .unwrap();
    let put = tokio::spawn({
        let uri = format!("/api/v1/agents/{}", agent.id);
        async move { api.put(&uri, json!({"model":"claude-sonnet-4-6"})).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let registration = tokio::spawn({
        let map = state.interrupt_map.clone();
        let agent_id = agent.id.clone();
        async move {
            saturn::interrupt::begin_compaction(&map, &agent_id)
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!put.is_finished() && !registration.is_finished());
    drop(boundary);

    put.await.unwrap().ok();
    let compaction = registration.await.unwrap();
    assert!(saturn::interrupt::is_compacting(
        &state.interrupt_map,
        &agent.id
    ));
    assert_eq!(
        *interrupt_rx.borrow_and_update(),
        None,
        "PUT won the shared FIFO boundary before compaction registered"
    );
    assert_eq!(
        agent_row(&state.pool, &agent.id).await.model.as_deref(),
        Some("claude-sonnet-4-6")
    );
    drop(compaction);
}

#[tokio::test]
async fn compaction_winning_revert_boundary_remaps_the_captured_anchor() {
    let mut live = live_turn("turn being reset").await;
    let pool = &live.state.pool;
    let anchor_seq = *live.seqs.last().unwrap();

    assert_eq!(live.started.recv().await, Some(1));
    let boundary = saturn::interrupt::lock_finalization(&live.state.interrupt_map, &live.agent_id)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let revert = tokio::spawn({
        let api = live.api.clone();
        let uri = format!("/api/v1/agents/{}/revert", live.agent_id);
        async move { api.post(&uri, json!({"from_seq": anchor_seq})).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !revert.is_finished(),
        "revert must queue behind compaction commit"
    );
    drop(boundary);

    let body = revert.await.unwrap().ok();
    assert!(body["deleted"].as_u64().unwrap() >= 1);
    live.turn
        .await
        .unwrap()
        .expect("compaction-first stop ends normally");
    assert_eq!(
        live.attempts.lock().unwrap().len(),
        1,
        "no normal request follows stop"
    );

    let history = db::get_history_messages(pool, &live.agent_id)
        .await
        .unwrap();
    assert_eq!(
        history.len(),
        1,
        "remapped cut preserves the compacted prefix"
    );
    assert!(format!("{history:?}").contains("Context Summary"));
}

#[tokio::test]
async fn summarized_anchor_is_rejected_before_stop_or_inbox_side_effects() {
    let (server, mut started, _attempts) = racing_server().await;
    let (app, state) = app().await;
    let pool = &state.pool;
    let api = Api::login(&app, "summarized-anchor-editor").await;
    let agent_id = agent_with_history(pool).await;
    let summarized_seq = history_entries(pool, &agent_id).await[0]["seq"]
        .as_i64()
        .unwrap();
    let queued = create_test_message(pool, &agent_id, "must remain queued").await;
    let asker = create_test_agent(pool, "anchor-asker", None).await;
    let callback = create_test_callback(pool, &asker.id, Some(&agent_id), 30).await;
    set_executing(pool, &agent_id).await;

    let ctx = executor_against(&state, &server);
    let mut interrupt_rx = register(&state, &agent_id);
    let mut events = state.events.subscribe();
    let compact = tokio::spawn({
        let agent_id = agent_id.clone();
        async move {
            ctx.compact(&agent_id, 50_000, Some(&mut interrupt_rx))
                .await
        }
    });

    assert_eq!(started.recv().await, Some(1));
    let boundary = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent_id)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let revert = tokio::spawn({
        let uri = format!("/api/v1/agents/{agent_id}/revert");
        async move { api.post(&uri, json!({"from_seq": summarized_seq})).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(boundary);

    let compacted = compact
        .await
        .unwrap()
        .expect("compaction wins the boundary");
    revert
        .await
        .unwrap()
        .code(StatusCode::CONFLICT, "revert_anchor_changed");
    let persisted = db::get_history_messages(pool, &agent_id).await.unwrap();
    assert_eq!(format!("{persisted:?}"), format!("{compacted:?}"));
    assert!(!processed(pool, &queued.id).await);
    assert_eq!(
        callback_row(pool, &callback.id).await.status,
        db::CallbackStatus::Pending
    );
    assert_eq!(
        agent_row(pool, &agent_id).await.status,
        db::AgentStatus::Executing
    );
    for event in drain(&mut events) {
        assert!(!matches!(
            event,
            SystemEvent::AgentStopped { .. }
                | SystemEvent::CallbackFailed { .. }
                | SystemEvent::MessageDeleted { .. }
        ));
    }
}

#[tokio::test]
async fn rename_notice_during_summary_is_preserved_without_resummarizing() {
    const NOTICE: &str = "Your name has been changed";
    let (server, mut started, attempts) = racing_server().await;
    let (app, state) = app().await;
    let pool = &state.pool;
    let api = Api::login(&app, "rename-operator").await;
    let agent = create_test_agent(pool, "BeforeRename", None).await;
    let agent_id = agent.id.clone();
    seed_users(pool, &agent_id, historical_turns(36)).await;
    let queued = create_test_message(pool, &agent_id, "ONLY-QUEUED-MESSAGE").await;
    set_executing(pool, &agent_id).await;

    let endpoint = format!("{}/", server.uri());
    let mut ctx = executor(&state, MODEL, window(100_000, 50_000, 5_000), &endpoint);
    ctx.max_output_tokens = Some(16_000);
    let interrupt_rx = register(&state, &agent_id);
    let mut tap = Tap::new(&state.events, &[&agent_id]);
    let turn = spawn_turn(ctx, agent, interrupt_rx);

    assert_eq!(started.recv().await, Some(1));
    api.put(
        &format!("/api/v1/agents/{agent_id}"),
        json!({"title":"AfterRename"}),
    )
    .await
    .ok();
    assert_eq!(
        started.recv().await,
        Some(2),
        "next request is the turn, not a resummary"
    );
    turn.await.unwrap().expect("renamed turn succeeds");

    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one summary and one normal request");
    let summaries = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .filter(|body| body["stream"] != true)
        .count();
    assert_eq!(
        summaries, 1,
        "append-only notice must not repeat the provider summary"
    );
    let sent = format!("[runtime] {NOTICE}");
    assert_eq!(bodies[1].matches(&sent).count(), 1, "{}", bodies[1]);
    assert!(bodies[1].contains("ONLY-QUEUED-MESSAGE"));

    let rendered = rendered(&history_entries(pool, &agent_id).await);
    assert_eq!(rendered.matches(NOTICE).count(), 1, "{rendered}");
    let notice_pos = rendered.find(NOTICE).unwrap();
    let queued_pos = rendered.find("ONLY-QUEUED-MESSAGE").unwrap();
    assert!(
        notice_pos < queued_pos,
        "notice order was not preserved: {rendered}"
    );
    assert!(processed(pool, &queued.id).await);

    let notice_events = tap
        .drain_history()
        .into_iter()
        .filter(|entry| entry.to_string().contains(NOTICE))
        .count();
    assert_eq!(notice_events, 1, "rename notice event duplicated or lost");
}

#[tokio::test]
async fn rename_notice_at_commit_boundary_preserves_identity_order_and_fork_bound() {
    let (app, state) = app().await;
    let pool = &state.pool;
    let api = Api::login(&app, "boundary-renamer").await;
    let parent = create_test_agent(pool, "BoundaryBefore", None).await;
    for turn in 0..4 {
        let row = ChatMessage::assistant(format!("old-{turn}"));
        db::append_history_message(pool, &parent.id, &row, None, Some("self"))
            .await
            .unwrap();
    }
    let snapshot = db::get_history_snapshot(pool, &parent.id)
        .await
        .unwrap()
        .unwrap();
    let tail_start_seq = snapshot.revision.own_seq_at(3).unwrap();

    api.put(
        &format!("/api/v1/agents/{}", parent.id),
        json!({"title":"BoundaryAfter"}),
    )
    .await
    .ok();
    type StoredRow = (i64, String, String, Option<String>, Option<String>, i64);
    type ReinsertedRow = (String, String, Option<String>, Option<String>, i64);
    let mut appended: StoredRow = sqlx::query_as(
        "SELECT rowid, id, message_json, message_id, from_label, created_at
         FROM agent_history WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&parent.id)
    .fetch_one(pool)
    .await
    .unwrap();
    exec(
        pool,
        "UPDATE agent_history SET message_id = 'notice-link' WHERE rowid = ?",
        &[&appended.0.to_string()],
    )
    .await;
    appended.3 = Some("notice-link".to_string());
    let fork = fork(pool, "boundary-fork", &parent, Some(appended.0)).await;

    let reconciled = db::commit_history_compaction(
        pool,
        &snapshot.revision,
        &ChatMessage::assistant("boundary summary"),
        db::HistoryCompactionMode::PrefixKeepTail { tail_start_seq },
    )
    .await
    .unwrap();
    assert_eq!(reconciled, 1);

    let after: Vec<ReinsertedRow> = sqlx::query_as(
        "SELECT id, message_json, message_id, from_label, created_at
         FROM agent_history WHERE agent_id = ? ORDER BY rowid ASC",
    )
    .bind(&parent.id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(after.len(), 3, "summary, original tail, appended notice");
    assert_eq!(
        after.last().unwrap(),
        &(appended.1, appended.2, appended.3, appended.4, appended.5),
        "append identity, JSON, linkage, label, or timestamp changed"
    );
    let fork_view = db::get_history_messages(pool, &fork.id).await.unwrap();
    let rendered = format!("{fork_view:?}");
    assert!(rendered.contains("boundary summary"), "{rendered}");
    assert!(rendered.contains("old-3"), "{rendered}");
    assert!(rendered.contains("BoundaryBefore"), "{rendered}");
    assert!(rendered.contains("BoundaryAfter"), "{rendered}");
}

#[tokio::test]
async fn post_commit_oversized_append_reenters_guard_before_bounded_normal_request() {
    let (server, mut started, attempts) = racing_server().await;
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "oversized-late-suffix", None).await;
    seed_users(pool, &agent.id, ["lorem ".repeat(2_000)]).await;
    let history = db::get_history_messages(pool, &agent.id).await.unwrap();
    let threshold = saturn::context::count_history_tokens(&history) + 1;
    create_test_message(pool, &agent.id, "ordinary turn").await;
    set_executing(pool, &agent.id).await;

    let endpoint = format!("{}/", server.uri());
    let ctx = executor(&state, MODEL, window(100_000, threshold, 1_000), &endpoint);
    let (_interrupt_tx, interrupt_rx) = watch::channel(None);
    let agent_id = agent.id.clone();
    let turn = tokio::spawn(async move { ctx.execute(agent, interrupt_rx).await });

    assert_eq!(started.recv().await, Some(1));
    // The in-memory test DB has one pooled connection. Hold it until the first
    // commit is queued, then queue the append behind commit but ahead of the
    // authoritative post-commit reload: returned append metadata is zero,
    // while the actual reloaded history includes this oversized row.
    let held = pool.acquire().await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let append = tokio::spawn({
        let pool = pool.clone();
        let agent_id = agent_id.clone();
        async move {
            let late = ChatMessage::user("late ".repeat(threshold + 1_000));
            db::append_history_message(&pool, &agent_id, &late, None, Some("system"))
                .await
                .unwrap();
        }
    });
    tokio::task::yield_now().await;
    drop(held);
    append.await.unwrap();

    assert_eq!(
        started.recv().await,
        Some(2),
        "post-commit append must re-enter the guard before a normal request"
    );
    turn.await
        .unwrap()
        .expect("two compactions precede a bounded recovered normal request");

    let bodies = attempts.lock().unwrap().clone();
    assert!(
        bodies.len() >= 2,
        "both bounded mid-turn compactions must run"
    );
    let normal = bodies
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .filter(|body| body["stream"] == true)
        .collect::<Vec<_>>();
    assert_eq!(
        normal.len(),
        1,
        "two bounded compactions must recover instead of acknowledging an unanswered turn"
    );
    assert!(normal[0].to_string().len() < 1024 * 1024);
    assert!(
        saturn::context::count_tokens(&normal[0].to_string())
            + (normal[0]["max_tokens"].as_u64().unwrap_or(0) as usize)
            < 100_000
    );
    let history = db::get_history_messages(pool, &agent_id).await.unwrap();
    assert!(
        format!("{history:?}").contains("normal answer"),
        "bounded recovery must retain the actual provider answer"
    );
}

#[tokio::test]
async fn compacted_unanswered_tool_history_redispatches_and_fork_answers_only_model_text() {
    type HistoryIdentity = (String, Option<String>, Option<String>, i64, i64);
    async fn identities(pool: &SqlitePool, agent_id: &str) -> Vec<HistoryIdentity> {
        sqlx::query_as(
            "SELECT id, message_id, from_label, created_at, rowid FROM agent_history
             WHERE agent_id = ? ORDER BY rowid",
        )
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }
    for (is_fork, has_result) in [(false, true), (false, false), (true, true), (true, false)] {
        let case = format!("fork={is_fork} result={has_result}");
        let (_, state) = app().await;
        let pool = &state.pool;
        let source = create_test_agent(pool, "source", None).await;
        let (agent, callback) = if is_fork {
            let fork = fork(pool, "fork", &source, None).await;
            let callback = create_test_callback(pool, &source.id, Some(&fork.id), 60).await;
            db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
                .await
                .unwrap();
            (agent_row(pool, &fork.id).await, Some(callback))
        } else {
            (source.clone(), None)
        };
        let message = create_test_message(pool, &agent.id, "finish the operation").await;
        let request = ChatMessage::user("finish the operation");
        db::append_history_message(
            pool,
            &agent.id,
            &request,
            Some(&message.id),
            Some("user:u1:Test"),
        )
        .await
        .unwrap();
        let calls = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
            call_id: "historical".into(),
            fn_name: "send_message".into(),
            fn_arguments: json!({"to_agent":source.id, "payload":"already performed"}),
            thought_signatures: None,
        }]));
        db::append_history_message(pool, &agent.id, &calls, None, Some("self"))
            .await
            .unwrap();
        if has_result {
            let result = ChatMessage::from(ToolResponse::new(
                "historical",
                r#"{"status":"sent","message_id":"already-sent"}"#,
            ));
            db::append_history_message(pool, &agent.id, &result, None, Some("self"))
                .await
                .unwrap();
        }
        let (server, _started, attempts) = racing_server().await;
        let ctx = executor(&state, MODEL, roomy(), &format!("{}/", server.uri()));
        let before = identities(pool, &agent.id).await;
        let projected = ctx.compact(&agent.id, 600_000, None).await.unwrap();
        assert!(
            attempts.lock().unwrap().is_empty(),
            "{case}: projection-only path needs no provider summary"
        );
        assert_eq!(projected.last().unwrap().role, ChatRole::User, "{case}");
        assert!(
            db::has_history_for_message(pool, &agent.id, &message.id)
                .await
                .unwrap(),
            "{case}"
        );
        let after = identities(pool, &agent.id).await;
        for (original, retained) in before.iter().zip(after.iter().skip(1)) {
            assert_eq!(
                (&original.0, &original.1, &original.2, original.3),
                (&retained.0, &retained.1, &retained.2, retained.3),
                "{case}"
            );
            assert!(retained.4 > original.4, "{case}");
        }
        execute(&ctx, &agent).await;
        let bodies = attempts.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            1,
            "{case}: unanswered projected history must request the model"
        );
        let request: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(request["stream"], true, "{case}");
        // A message without a cache marker is sent as a plain string.
        let texts = |message: &Value| match &message["content"] {
            Value::String(text) => vec![text.clone()],
            blocks => {
                let blocks = blocks.as_array().unwrap().iter();
                let text = blocks.map(|block| {
                    assert_eq!(block["type"], "text", "{case}: {block}");
                    block["text"].as_str().unwrap().to_owned()
                });
                text.collect()
            }
        };
        let sent = request["messages"].as_array().unwrap().iter();
        let sent: Vec<String> = sent.flat_map(texts).collect();
        assert!(
            sent.iter()
                .any(|text| text.contains("finish the operation")),
            "{case}: {sent:?}"
        );
        assert!(processed(pool, &message.id).await, "{case}");
        let inbox = db::get_agent_inbox(pool, &source.id, false).await.unwrap();
        if let Some(callback) = callback {
            let settled = callback_row(pool, &callback.id).await;
            assert_eq!(settled.status, db::CallbackStatus::Fulfilled, "{case}");
            assert_eq!(
                settled.response_payload.as_deref(),
                Some("normal answer"),
                "{case}"
            );
            assert_eq!(
                inbox.len(),
                1,
                "{case}: only callback answer, never historical side-effect replay"
            );
        } else {
            assert!(inbox.is_empty(), "{case}");
        }
    }
}

#[tokio::test]
async fn bounded_boundary_projection_reaches_the_next_provider_request() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "bounded-request", None).await;
    // Normal-sized parts keep the aggregate token pressure; a single giant
    // part would be archived by ingress before compaction.
    let parts = [20_000, 20_000, 20_000, 20_000, 16_729].map(|tokens| " x".repeat(tokens));
    seed_users(pool, &agent.id, parts).await;
    let calls = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
        call_id: "large".into(),
        fn_name: "read_file".into(),
        fn_arguments: json!({"path":"large.txt"}),
        thought_signatures: None,
    }]));
    let result = ChatMessage::from(ToolResponse::new(
        "large",
        json!({"content":" z".repeat(550_000),"file_hash":"abc"}).to_string(),
    ));
    for row in [calls, result] {
        db::append_history_message(pool, &agent.id, &row, None, Some("self"))
            .await
            .unwrap();
    }
    let message = create_test_message(pool, &agent.id, "continue after the read").await;
    let (server, _started, attempts) = racing_server().await;
    let endpoint = format!("{}/", server.uri());
    let ctx = executor(&state, MODEL, window(1_000_000, 90_000, 60_000), &endpoint);
    let raw_tokens = saturn::context::count_history_tokens(
        &db::get_history_messages(pool, &agent.id).await.unwrap(),
    );
    assert!(raw_tokens > 600_000);
    execute(&ctx, &agent).await;
    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "summary then exactly one normal request");
    let next: Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(next["stream"], true);
    let history = db::get_history_messages(pool, &agent.id).await.unwrap();
    assert_eq!(history[1].role, ChatRole::User);
    assert_eq!(
        saturn::context::count_history_tokens(&history[1..history.len() - 2]),
        60_000
    );
    assert!(history[0].content.parts().iter().any(|p| p
        .as_text()
        .is_some_and(|t| t.starts_with("[COMPACTED HISTORY - "))));
    assert!(saturn::context::count_tokens(&next.to_string()) < 600_000);
    assert!(processed(pool, &message.id).await);
}

#[tokio::test]
async fn dense_small_tools_compact_within_the_provider_window() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "dense-small", None).await;
    for i in 0..1_500 {
        let id = format!("tiny-{i}");
        let call = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
            call_id: id.clone(),
            fn_name: "bash".into(),
            fn_arguments: json!({"command":"true"}),
            thought_signatures: None,
        }]));
        let result = ChatMessage::from(ToolResponse::new(
            id,
            r#"{"exit_code":0,"stdout":"","stderr":""}"#,
        ));
        for row in [call, result] {
            db::append_history_message(pool, &agent.id, &row, None, Some("self"))
                .await
                .unwrap();
        }
    }
    let queued = create_test_message(pool, &agent.id, "continue after the commands").await;
    let (server, _started, attempts) = racing_server().await;
    let endpoint = format!("{}/", server.uri());
    let mut ctx = executor(&state, MODEL, window(60_000, 30_000, 3_000), &endpoint);
    ctx.max_output_tokens = Some(2_000);
    execute(&ctx, &agent).await;
    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one bounded summary, one continuation");
    for body in &bodies {
        let parsed: Value = serde_json::from_str(body).unwrap();
        let tokens = saturn::context::count_tokens(body);
        let output = parsed["max_tokens"].as_u64().unwrap() as usize;
        assert!(
            tokens + output <= 60_000,
            "request over window: input={tokens} output={output}"
        );
    }
    assert!(processed(pool, &queued.id).await);
}

#[tokio::test]
async fn oversized_summary_input_is_preserved_before_provider_dispatch() {
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent = create_test_agent(pool, "input-budget", None).await;
    seed_users(pool, &agent.id, [" x".repeat(20_000)]).await;
    let before = db::get_own_history_rowids(pool, &agent.id).await.unwrap();
    let (server, _started, attempts) = racing_server().await;
    let endpoint = format!("{}/", server.uri());
    let mut ctx = executor(&state, MODEL, window(20_000, 10_000, 1_000), &endpoint);
    ctx.max_output_tokens = Some(2_000);
    let bounded = ctx.compact(&agent.id, 20_000, None).await.unwrap();
    assert!(serde_json::to_string(&bounded)
        .unwrap()
        .contains("Bounded context excerpt"));
    assert!(attempts.lock().unwrap().is_empty());
    assert_ne!(
        before,
        db::get_own_history_rowids(pool, &agent.id).await.unwrap()
    );
    let archived = std::fs::read_dir(ctx.workspace_dir.as_ref().unwrap())
        .unwrap()
        .any(|entry| {
            std::fs::read_to_string(entry.unwrap().path()).unwrap() == " x".repeat(20_000)
        });
    assert!(archived);
    let (_tx, mut rx) = watch::channel(Some(InterruptCause::OperatorStop));
    assert!(matches!(
        ctx.compact(&agent.id, 20_000, Some(&mut rx)).await,
        Err(CompactionError::Interrupted {
            cause: InterruptCause::OperatorStop
        })
    ));
    assert!(attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn summary_retries_use_the_same_request_and_stop_on_the_fourth_failure() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_, state) = app().await;
    let agent_id = agent_with_history(&state.pool).await;
    let server = MockServer::start().await;
    let count = Arc::new(AtomicUsize::new(0));
    let attempts = count.clone();
    Mock::given(method("POST"))
        .respond_with(
            move |_: &Request| match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(400),
                1 => ResponseTemplate::new(200).set_body_json(refusal_body()),
                2 => ResponseTemplate::new(200).set_body_json(message(json!([]), "end_turn")),
                _ => ResponseTemplate::new(503),
            },
        )
        .mount(&server)
        .await;
    let ctx = executor_against(&state, &server);
    let (_tx, mut rx) = watch::channel(Some(InterruptCause::PriorityMessage));
    let result = ctx.compact(&agent_id, 50_000, Some(&mut rx)).await;
    assert!(matches!(result, Err(CompactionError::Llm(_))));
    assert_eq!(count.load(Ordering::SeqCst), 4);
    let requests = server.received_requests().await.unwrap();
    for request in &requests[1..] {
        assert_eq!(request.body, requests[0].body);
    }
    let history = db::get_history_messages(&state.pool, &agent_id)
        .await
        .unwrap();
    assert!(!format!("{history:?}").contains("COMPACTED HISTORY"));
}

#[tokio::test]
async fn summary_and_turn_errors_cannot_multiply_the_retry_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let summaries = Arc::new(AtomicUsize::new(0));
    let turns = Arc::new(AtomicUsize::new(0));
    let (summary_count, turn_count) = (summaries.clone(), turns.clone());
    Mock::given(method("POST"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["stream"] == true {
                turn_count.fetch_add(1, Ordering::SeqCst);
            } else if summary_count.fetch_add(1, Ordering::SeqCst) >= 2 {
                return ResponseTemplate::new(200).set_body_json(summary_body());
            }
            ResponseTemplate::new(503).set_body_json(json!({"error":{"message":"fixture"}}))
        })
        .mount(&server)
        .await;
    let (_, state) = app().await;
    let pool = &state.pool;
    let agent_id = agent_with_history(pool).await;
    let agent = agent_row(pool, &agent_id).await;
    let message = create_test_message(pool, &agent_id, "answer after compaction").await;
    let mut ctx = executor_against(&state, &server);
    ctx.context_config.max_tokens = 1_000_000;
    ctx.context_config.compact_threshold = 20_000;
    ctx.skills_config.enabled = false;
    let error = execute_err(&ctx, &agent).await;
    assert!(matches!(error, ExecutorError::Llm(_)), "{error:?}");
    assert_eq!(
        summaries.load(Ordering::SeqCst),
        3,
        "two retries then summary success"
    );
    assert_eq!(
        turns.load(Ordering::SeqCst),
        2,
        "only one retry remains for the normal turn"
    );
    assert!(!processed(pool, &message.id).await);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[1].body, requests[2].body);
    assert_eq!(requests[3].body, requests[4].body);
}
