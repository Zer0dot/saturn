//! Compaction must reach the provider with the same options the turn uses:
//! the refusal fallback classifier models need, and an explicit `max_tokens`
//! (Anthropic counts `input + max_tokens` against the context window, so the
//! adapter's 64K/128K default silently eats the headroom compaction needs).
//! Every attempt must also land exactly one terminal SSE event.

use saturn::context::{compact_history_in_workspace as compact_history, CompactionError};
use saturn::db;
use saturn::events::SystemEvent;
use saturn::executor::{
    output_budget, provider_chat_options, ExecutorContext, COMPACTION_MAX_OUTPUT_TOKENS,
};
use serde_json::Value;
use tokio::sync::broadcast;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::test_pool;

const MODEL: &str = "claude-fable-5";

fn client_for(base_url: String) -> genai::Client {
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut t: genai::ServiceTarget| {
            t.endpoint = genai::resolver::Endpoint::from_owned(base_url.clone());
            t.auth = genai::resolver::AuthData::from_single("test-key".to_string());
            Ok(t)
        },
    );
    genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds")
}

fn context_config() -> saturn::config::ContextConfig {
    saturn::config::ContextConfig {
        max_tokens: 1_000_000,
        compact_threshold: 800_000,
        compact_tail_tokens: 30_000,
    }
}

/// Stand-in options for the `compact_history` pass-through tests; the real
/// builder is pinned separately by `production_compaction_options_*`.
fn compaction_options() -> genai::chat::ChatOptions {
    provider_chat_options("off", None, false, MODEL).with_max_tokens(output_budget(
        &context_config(),
        COMPACTION_MAX_OUTPUT_TOKENS,
    ))
}

/// History with an older prefix beyond the 30k tail budget.
async fn agent_with_history(pool: &sqlx::SqlitePool) -> String {
    let agent = db::create_agent(pool, "compactee", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let filler = "lorem ipsum dolor sit amet ".repeat(1_200);
    for i in 0..6 {
        let m = genai::chat::ChatMessage::user(format!("{filler} turn {i}"));
        db::append_history_message(pool, &agent.id, &m, None, Some("user"))
            .await
            .unwrap();
    }
    agent.id
}

/// Drain the broadcast channel into the compaction-relevant event names.
fn drain_compaction_events(rx: &mut broadcast::Receiver<SystemEvent>) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            SystemEvent::CompactionStarted { .. } => seen.push("started".into()),
            SystemEvent::CompactionCompleted { summary_len, .. } => {
                seen.push(format!("completed:{summary_len}"))
            }
            SystemEvent::CompactionFailed { .. } => seen.push("failed".into()),
            _ => {}
        }
    }
    seen
}

async fn anthropic_mock(body: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    server
}

fn refusal_body() -> Value {
    // Classifier decline: HTTP 200, empty content, `stop_reason:"refusal"`.
    serde_json::json!({
        "id": "msg_refusal",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": [],
        "stop_reason": "refusal",
        "usage": {"input_tokens": 12, "output_tokens": 0},
    })
}

fn summary_body() -> Value {
    serde_json::json!({
        "id": "msg_ok",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": [{"type": "text", "text": "## Context Summary\nall good"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 12, "output_tokens": 8},
    })
}

fn persisted_summary_len(history: &[genai::chat::ChatMessage]) -> usize {
    let text = history[0].content.parts()[0].as_text().unwrap();
    text.split_once("\n\n").unwrap().1.strip_suffix("\n\n[tool#/result# are historical records; output bodies omitted; never replay automatically.]").unwrap().len()
}

async fn sent_request_body(server: &MockServer) -> Value {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "compaction should issue exactly one call");
    serde_json::from_slice(&reqs[0].body).unwrap()
}

#[tokio::test]
async fn compaction_request_carries_refusal_fallback_and_bounded_max_tokens() {
    let archive = tempfile::tempdir().unwrap();
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = anthropic_mock(summary_body()).await;
    let (tx, _rx) = broadcast::channel(64);

    compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect("summary response compacts");

    let body = sent_request_body(&server).await;
    assert_eq!(
        body["fallbacks"][0]["model"], "claude-opus-4-8",
        "classifier models must carry the server-side fallback: {body}"
    );
    assert_eq!(
        body["max_tokens"], COMPACTION_MAX_OUTPUT_TOKENS,
        "output reservation must be explicit and small, not the adapter default"
    );
    assert_eq!(
        body["thinking"]["type"], "adaptive",
        "adaptive shim must ride along too"
    );
}

#[tokio::test]
async fn a_fork_past_its_snapshot_bound_keeps_a_verbatim_tail() {
    let archive = tempfile::tempdir().unwrap();
    // Whole-replace is forced only while inherited rows exist, because the
    // split index can't map across them. A fork whose bound compaction already
    // cleared owns every row, so degrading it to whole-replace would burn its
    // recent context on every later compaction.
    let pool = test_pool().await;
    let parent = db::create_agent(
        &pool,
        "bound-parent",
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
    let fork = db::create_ephemeral_agent(
        &pool,
        "bound-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        None,
    )
    .await
    .unwrap();
    let filler = "lorem ipsum dolor sit amet ".repeat(400);
    for i in 0..6 {
        let m = genai::chat::ChatMessage::user(format!("{filler} turn {i}"));
        db::append_history_message(&pool, &fork.id, &m, None, Some("self"))
            .await
            .unwrap();
    }

    let server = anthropic_mock(summary_body()).await;
    let (tx, _rx) = broadcast::channel(64);
    let after = compact_history(
        &pool,
        &fork.id,
        MODEL,
        &client_for(format!("{}/", server.uri())),
        &tx,
        3_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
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
}

#[tokio::test]
async fn production_compaction_call_sends_the_builder_it_owns() {
    // The two halves — builder correctness and pass-through — are pinned
    // separately; without this, swapping the production call to default
    // options restores the original bug with the suite still green.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = anthropic_mock(summary_body()).await;
    let mut ctx = executor_for(pool, MODEL, context_config());
    ctx.client = client_for(format!("{}/", server.uri()));

    ctx.compact(&agent_id, 500_000, None)
        .await
        .expect("summary response compacts");

    let body = sent_request_body(&server).await;
    assert_eq!(body["fallbacks"][0]["model"], "claude-opus-4-8", "{body}");
    assert_eq!(body["max_tokens"], COMPACTION_MAX_OUTPUT_TOKENS, "{body}");
    assert_eq!(body["thinking"]["type"], "adaptive", "{body}");
}

#[tokio::test]
async fn classifier_decline_reports_refusal_not_empty_summary() {
    let archive = tempfile::tempdir().unwrap();
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = anthropic_mock(refusal_body()).await;
    let (tx, _rx) = broadcast::channel(64);

    let err = compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect_err("a decline is a failure, not an empty summary");

    assert!(
        matches!(err, CompactionError::Refusal { ref model } if model == MODEL),
        "decline must be distinguishable from a textless completion; got {err:?}"
    );
}

#[tokio::test]
async fn every_attempt_emits_exactly_one_terminal_event() {
    let archive = tempfile::tempdir().unwrap();
    let pool = test_pool().await;
    let (tx, mut rx) = broadcast::channel(64);

    // Success rewrites history and reports the summary length.
    let agent_id = agent_with_history(&pool).await;
    let ok_server = anthropic_mock(summary_body()).await;
    let compacted = compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", ok_server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .unwrap();
    assert_eq!(
        drain_compaction_events(&mut rx),
        vec![format!("completed:{}", persisted_summary_len(&compacted))],
        "a successful compaction reports the summary it wrote"
    );

    // An agent with no history is a no-op, not a failure — but it must still
    // close out the attempt or the visualizer's ring never clears.
    let empty = db::create_agent(&pool, "empty", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let noop_server = anthropic_mock(summary_body()).await;
    compact_history(
        &pool,
        &empty.id,
        MODEL,
        &client_for(format!("{}/", noop_server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .unwrap();
    assert_eq!(
        drain_compaction_events(&mut rx),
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
async fn truncated_summary_is_refused_rather_than_committed() {
    let archive = tempfile::tempdir().unwrap();
    // Committing it would delete the rows the summary never covered.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let before = db::get_history_messages(&pool, &agent_id).await.unwrap();
    let mut body = summary_body();
    body["stop_reason"] = serde_json::json!("max_tokens");
    let server = anthropic_mock(body).await;
    let (tx, _rx) = broadcast::channel(64);

    let err = compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect_err("a truncated summary must not be committed");

    assert!(
        matches!(err, CompactionError::Truncated { .. }),
        "got {err:?}"
    );
    // The halt message is the operator's only signal, so it must report the
    // budget actually sent — not a knob that may have had no part in it.
    let msg = err.to_string();
    let reserved = compaction_options().max_tokens.expect("anthropic reserves");
    assert!(msg.contains(&reserved.to_string()), "budget missing: {msg}");
    let after = db::get_history_messages(&pool, &agent_id).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    assert_eq!(
        after.len(),
        before.len() + 1,
        "one retry notice, no committed summary"
    );
    assert_eq!(
        serde_json::to_value(&after[..before.len()]).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "history must survive intact"
    );
    assert_eq!(after.last().unwrap().role, genai::chat::ChatRole::System);
}

struct TestExecutor {
    inner: ExecutorContext,
    _archive: std::sync::Arc<tempfile::TempDir>,
}
impl std::ops::Deref for TestExecutor {
    type Target = ExecutorContext;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for TestExecutor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Minimal executor; only the options builders are exercised here.
fn executor_for(
    pool: sqlx::SqlitePool,
    model: &str,
    cfg: saturn::config::ContextConfig,
) -> TestExecutor {
    let archive = tempfile::tempdir().unwrap();
    let config = saturn::config::Config::default();
    let sandbox = std::sync::Arc::new(
        saturn::tools::sandbox::SandboxPolicy::from_config(&config.tools.sandbox).unwrap(),
    );
    let inner = saturn::executor::ExecutorContext {
        pool: pool.clone(),
        model: std::sync::Arc::new(model.to_string()),
        reasoning_effort: std::sync::Arc::new("high".to_string()),
        tools_config: config.tools.clone(),
        workspace_config: config.workspace.clone(),
        mcp_config: config.mcp.clone(),
        limits_config: config.limits.clone(),
        skills_config: config.skills.clone(),
        api_config: config.api.clone(),
        context_config: cfg,
        max_output_tokens: Some(64_000),
        max_output_override: None,
        uploads_dir: config.uploads.dir.clone(),
        events: broadcast::channel(8).0,
        sandbox: sandbox.clone(),
        protected_paths: std::sync::Arc::new(
            saturn::tools::protected::ProtectedPaths::from_config(&[]),
        ),
        client: client_for("http://127.0.0.1:1/".to_string()),
        resolved_tiers: std::sync::Arc::new(saturn::config::ResolvedTiers {
            cheap: model.into(),
            normal: model.into(),
            powerful: model.into(),
            default_model: model.into(),
            cheap_alias: model.into(),
            normal_alias: model.into(),
            powerful_alias: model.into(),
            default_tier: "normal".into(),
            reasoning_effort: "high".into(),
            efforts: Default::default(),
        }),
        workspace_dir: Some(archive.path().to_path_buf()),
        shared_dir: None,
        credential_key: crate::common::test_credential_key(),
        mcp: saturn::mcp::McpSupervisor::new(
            pool,
            saturn::mcp::McpSpawnConfig {
                sandbox: saturn::tools::sandbox::SandboxPolicy::from_config(&config.tools.sandbox)
                    .unwrap(),
                run_as_user: None,
                ..Default::default()
            },
        ),
        interrupt_map: crate::common::empty_interrupt_map(),
        provider_keys: std::sync::Arc::new(std::sync::RwLock::new(Default::default())),
        models_overrides: std::sync::Arc::new(std::sync::RwLock::new(Default::default())),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        demos: Default::default(),
        watcher_runtime: saturn::watcher::WatcherRuntime::new(),
        github_config: config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Default::default(),
    };
    TestExecutor {
        inner,
        _archive: std::sync::Arc::new(archive),
    }
}

#[tokio::test]
async fn production_compaction_options_carry_the_fallback_and_reservation() {
    // Locks the real builder, not a mirror: replacing its body with
    // `ChatOptions::default()` must fail here.
    let pool = test_pool().await;
    let ctx = executor_for(pool, MODEL, context_config());
    let opts = ctx.compaction_chat_options();

    assert_eq!(
        opts.max_tokens,
        Some(COMPACTION_MAX_OUTPUT_TOKENS),
        "compaction must reserve its own bounded output budget"
    );
    let body = opts
        .extra_body
        .expect("classifier models need an extra body");
    assert_eq!(body["fallbacks"][0]["model"], "claude-opus-4-8");
    assert_eq!(body["thinking"]["type"], "adaptive");
    // Effort "off" keeps genai from deriving a legacy budget_tokens.
    assert!(body.get("output_config").is_none(), "got {body}");
}

#[tokio::test]
async fn blank_summary_is_refused_rather_than_committed() {
    let archive = tempfile::tempdir().unwrap();
    // genai keeps whitespace-only text blocks, so `Some("\n")` reaches us;
    // committing it would delete the prefix it was supposed to replace.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let before = db::get_history_messages(&pool, &agent_id).await.unwrap();
    let mut body = summary_body();
    body["content"][0]["text"] = serde_json::json!("   \n  ");
    let server = anthropic_mock(body).await;
    let (tx, _rx) = broadcast::channel(64);

    let err = compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", server.uri())),
        &tx,
        30_000,
        &compaction_options(),
        None,
        None,
        archive.path(),
    )
    .await
    .expect_err("a blank summary is not a summary");

    assert!(matches!(err, CompactionError::NoSummary), "got {err:?}");
    let after = db::get_history_messages(&pool, &agent_id).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    assert_eq!(
        after.len(),
        before.len() + 1,
        "one retry notice, no committed summary"
    );
    assert_eq!(
        serde_json::to_value(&after[..before.len()]).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "history must survive intact"
    );
    assert_eq!(after.last().unwrap().role, genai::chat::ChatRole::System);
}

/// Executor whose compaction call hits `server`, with a low enough threshold
/// that any history trips it.
async fn executor_against(pool: sqlx::SqlitePool, server: &MockServer) -> TestExecutor {
    let cfg = saturn::config::ContextConfig {
        max_tokens: 100_000,
        compact_threshold: 1_000,
        compact_tail_tokens: 100,
    };
    let mut ctx = executor_for(pool, MODEL, cfg);
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx
}

#[tokio::test]
async fn compact_emits_started_then_exactly_one_terminal_event() {
    // The pair is owned by this method so no phase can emit one without the
    // other; a failed attempt that only emits `started` latches the ring.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = anthropic_mock(refusal_body()).await;
    let ctx = executor_against(pool.clone(), &server).await;
    let mut rx = ctx.events.subscribe();

    ctx.compact(&agent_id, 50_000, None)
        .await
        .expect_err("refusal");
    assert_eq!(
        drain_compaction_events(&mut rx),
        vec!["started".to_string(), "failed".to_string()]
    );

    let ok_server = anthropic_mock(summary_body()).await;
    let ok_ctx = executor_against(pool.clone(), &ok_server).await;
    let mut ok_rx = ok_ctx.events.subscribe();
    let compacted = ok_ctx
        .compact(&agent_id, 50_000, None)
        .await
        .expect("summary");
    assert_eq!(
        drain_compaction_events(&mut ok_rx),
        vec![
            "started".to_string(),
            format!("completed:{}", persisted_summary_len(&compacted))
        ]
    );
}

#[tokio::test]
async fn a_terminal_compaction_failure_halts_the_turn() {
    // The classifier is unit-tested, but nothing proved the caller acts on it:
    // returning Ok(history) here marches the agent into the window wall.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = anthropic_mock(refusal_body()).await;
    let ctx = executor_against(pool.clone(), &server).await;
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();

    let err = ctx
        .pre_turn_compaction(&agent_id, history, 50_000, None)
        .await
        .expect_err("a refusal cannot be retried into success");
    assert!(
        matches!(err, saturn::executor::ExecutorError::Compaction(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn exhausted_transient_compaction_failure_halts_after_four_attempts() {
    // A 503 clears on its own; halting would strand the agent on a blip.
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let ctx = executor_against(pool.clone(), &server).await;
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();

    let error = ctx
        .pre_turn_compaction(&agent_id, history, 50_000, None)
        .await
        .expect_err("the shared retry budget must eventually halt");
    assert!(matches!(
        error,
        saturn::executor::ExecutorError::Compaction(CompactionError::Llm(_))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn turn_and_compaction_reservations_use_their_own_budgets() {
    // Literals, not the constants: asserting a constant against itself would
    // survive the two being swapped, which silently gives compaction the
    // turn's 64K and starves the turn down to 32K.
    let pool = test_pool().await;
    let ctx = executor_for(pool, MODEL, context_config());
    assert_eq!(ctx.compaction_chat_options().max_tokens, Some(32_000));
    assert_eq!(
        ctx.chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
            .max_tokens,
        Some(64_000),
        "the turn keeps its own, larger reservation"
    );
}

#[tokio::test]
async fn non_anthropic_models_get_a_reservation_only_from_a_known_cap() {
    // A guessed value can exceed a provider's own output cap (DeepSeek 400s).
    let pool = test_pool().await;
    let mut ctx = executor_for(pool, "openai::kimi-k2.6", context_config());
    ctx.max_output_tokens = None;
    assert_eq!(ctx.compaction_chat_options().max_tokens, None);
    assert_eq!(
        ctx.chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
            .max_tokens,
        None
    );
    ctx.max_output_tokens = Some(16_000);
    assert_eq!(ctx.compaction_chat_options().max_tokens, Some(16_000));
}

#[tokio::test]
async fn the_codex_backend_never_gets_an_output_limit() {
    let pool = test_pool().await;
    let model = "openai_resp::gpt-5.6";
    let mut ctx = executor_for(pool, model, context_config());
    ctx.max_output_override = Some(16_000);
    ctx.models_overrides.write().unwrap().insert(
        model.into(),
        saturn::config::ModelOverride {
            endpoint: Some(saturn::codex_oauth::BASE_URL.into()),
            ..Default::default()
        },
    );
    let turn = ctx.chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS);
    assert_eq!(turn.max_tokens, None);
}

#[tokio::test]
async fn turn_reservation_clears_the_legacy_thinking_budget() {
    // Pre-effort Anthropic models get a genai-derived `thinking.budget_tokens`
    // (24K at high effort); Anthropic rejects a `max_tokens` at or under it.
    // A tight window must raise the reservation, not drop it.
    let pool = test_pool().await;
    let tight = saturn::config::ContextConfig {
        max_tokens: 100_000,
        compact_threshold: 90_000,
        compact_tail_tokens: 5_000,
    };
    let mut ctx = executor_for(pool, "claude-haiku-4-5", tight);
    ctx.max_output_tokens = Some(64_000);

    let reserved = ctx
        .chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
        .max_tokens
        .expect("a reservation must still be sent");
    assert!(
        reserved > 24_000,
        "must clear the legacy budget, got {reserved}"
    );
}

#[tokio::test]
async fn reservation_survives_an_undiscovered_output_cap() {
    // Discovery is async and Anthropic-only; dropping the reservation when it
    // hasn't landed hands the window back to the adapter's 64K/128K default.
    let pool = test_pool().await;
    let mut ctx = executor_for(pool, MODEL, context_config());
    ctx.max_output_tokens = None;
    assert_eq!(
        ctx.compaction_chat_options().max_tokens,
        Some(COMPACTION_MAX_OUTPUT_TOKENS)
    );
}

#[tokio::test]
async fn reservation_never_exceeds_the_models_own_output_cap() {
    // Window headroom is 200K here, but an older model caps output at 8K —
    // reserving more is its own 400, which genai's default would have avoided.
    let pool = test_pool().await;
    let mut ctx = executor_for(pool, MODEL, context_config());
    ctx.max_output_tokens = Some(8_192);
    assert_eq!(ctx.compaction_chat_options().max_tokens, Some(8_192));
}

#[test]
fn output_budget_clamps_to_window_headroom() {
    // Roomy window: the ceiling wins.
    assert_eq!(
        output_budget(&context_config(), COMPACTION_MAX_OUTPUT_TOKENS),
        COMPACTION_MAX_OUTPUT_TOKENS
    );

    // Tight window: the reservation must shrink to the headroom the
    // threshold guarantees, or `input + max_tokens` overshoots the window.
    let tight = saturn::config::ContextConfig {
        max_tokens: 32_000,
        compact_threshold: 28_000,
        compact_tail_tokens: 4_000,
    };
    assert_eq!(output_budget(&tight, COMPACTION_MAX_OUTPUT_TOKENS), 4_000);

    // Degenerate config still leaves room for an error notice.
    let degenerate = saturn::config::ContextConfig {
        max_tokens: 8_000,
        compact_threshold: 8_000,
        compact_tail_tokens: 1_000,
    };
    assert_eq!(
        output_budget(&degenerate, COMPACTION_MAX_OUTPUT_TOKENS),
        1_024
    );
}

#[tokio::test]
async fn defaults_reserve_the_full_turn_output_ceiling() {
    // The reservation is exactly the gap the threshold leaves, so a threshold
    // set too close to the window silently shortens every reply. Shipped
    // defaults must fund a whole TURN_MAX_OUTPUT_TOKENS.
    let pool = test_pool().await;
    let cfg = saturn::config::Config::default().context.clone();
    let mut ctx = executor_for(pool, "claude-opus-4-8", cfg);
    ctx.max_output_tokens = Some(128_000);

    let reserved = ctx
        .chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
        .max_tokens
        .expect("anthropic reserves");
    assert_eq!(reserved, saturn::executor::TURN_MAX_OUTPUT_TOKENS);
}

#[test]
fn discovered_windows_fund_the_output_ceiling_without_gutting_history() {
    use saturn::config::discovered_threshold;
    let ceiling = saturn::executor::TURN_MAX_OUTPUT_TOKENS as usize;
    // Big windows keep the 80% rule; 200K-class windows widen to fund 64K.
    assert_eq!(discovered_threshold(1_000_000), 800_000);
    assert_eq!(discovered_threshold(200_000), 200_000 - ceiling);
    for max in [64_000, 100_000, 200_000, 400_000, 1_000_000] {
        let t = discovered_threshold(max);
        assert!(t < max, "threshold must stay under the window for {max}");
        assert!(t >= max / 2, "never trade away half the window for {max}");
    }
}

fn normal_answer_sse() -> String {
    let message_start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "normal-turn", "type": "message", "role": "assistant",
            "model": MODEL, "content": [], "stop_reason": null,
            "stop_sequence": null,
            "usage": {"input_tokens": 12, "output_tokens": 1}
        }
    });
    let block_start = serde_json::json!({
        "type":"content_block_start", "index":0,
        "content_block":{"type":"text", "text":""}
    });
    let block_delta = serde_json::json!({
        "type":"content_block_delta", "index":0,
        "delta":{"type":"text_delta", "text":"normal answer"}
    });
    let block_stop = serde_json::json!({"type":"content_block_stop", "index":0});
    let message_delta = serde_json::json!({
        "type":"message_delta",
        "delta":{"stop_reason":"end_turn", "stop_sequence":null},
        "usage":{"output_tokens":2}
    });
    let message_stop = serde_json::json!({"type":"message_stop"});
    [
        ("message_start", message_start),
        ("content_block_start", block_start),
        ("content_block_delta", block_delta),
        ("content_block_stop", block_stop),
        ("message_delta", message_delta),
        ("message_stop", message_stop),
    ]
    .into_iter()
    .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
    .collect()
}

#[derive(Clone)]
struct RacingSummaryResponder {
    attempts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    started: tokio::sync::mpsc::UnboundedSender<usize>,
}

impl wiremock::Respond for RacingSummaryResponder {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body).into_owned();
        let mut attempts = self.attempts.lock().unwrap();
        attempts.push(body.clone());
        let attempt = attempts.len();
        self.started.send(attempt).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        if parsed["stream"] == true {
            return ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .insert_header("content-type", "text/event-stream")
                .set_body_string(normal_answer_sse());
        }
        let seen_append = body.contains("APPENDED-DURING-COMPACTION");
        let seen_edit = body.contains("EDITED-SAME-ROW-COUNT");
        let text = format!(
            "## Context Summary\nappend={seen_append}; edit={seen_edit}; attempt={attempt}"
        );
        ResponseTemplate::new(200)
            .set_delay(std::time::Duration::from_millis(100))
            .set_body_json(serde_json::json!({
                "id": format!("msg_{attempt}"),
                "type": "message",
                "role": "assistant",
                "model": MODEL,
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 12, "output_tokens": 8},
            }))
    }
}

async fn racing_server() -> (
    MockServer,
    tokio::sync::mpsc::UnboundedReceiver<usize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let server = MockServer::start().await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(RacingSummaryResponder {
            attempts: attempts.clone(),
            started: tx,
        })
        .mount(&server)
        .await;
    (server, rx, attempts)
}

#[tokio::test]
async fn incompatible_history_edits_reload_and_resummarize_in_the_same_call() {
    let pool = test_pool().await;
    let agent_id = crate::common::create_test_agent(&pool, "race normal parts", None)
        .await
        .id;
    // Preserve the old 194,400-byte aggregate pressure without any single
    // part triggering the new 4,500-byte selected-budget excerpt boundary.
    for _ in 0..72 {
        db::append_history_message(
            &pool,
            &agent_id,
            &genai::chat::ChatMessage::user("lorem ipsum dolor sit amet ".repeat(100)),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let (server, mut started, attempts) = racing_server().await;
    let mut ctx = executor_against(pool.clone(), &server).await;
    ctx.context_config.compact_tail_tokens = 30_000;
    let compact = tokio::spawn({
        let agent_id = agent_id.clone();
        async move { ctx.compact(&agent_id, 50_000, None).await }
    });

    assert_eq!(started.recv().await, Some(1));
    for (attempt, text) in [(2, "EDITED-SAME-ROW-COUNT"), (3, "EDITED-AGAIN")] {
        let edited = serde_json::to_string(&genai::chat::ChatMessage::user(text)).unwrap();
        sqlx::query(
            "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
             (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
        )
        .bind(edited)
        .bind(&agent_id)
        .bind(&agent_id)
        .execute(&pool)
        .await
        .unwrap();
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
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let (server, mut started, attempts) = racing_server().await;
    let ctx = executor_against(pool.clone(), &server).await;
    let compact = tokio::spawn({
        let agent_id = agent_id.clone();
        async move { ctx.compact(&agent_id, 50_000, None).await }
    });

    for attempt in 1..=4 {
        assert_eq!(started.recv().await, Some(attempt));
        let edited =
            serde_json::to_string(&genai::chat::ChatMessage::user(format!("race-{attempt}")))
                .unwrap();
        sqlx::query(
            "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
             (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
        )
        .bind(edited)
        .bind(&agent_id)
        .bind(&agent_id)
        .execute(&pool)
        .await
        .unwrap();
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
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();
    let rendered = format!("{history:?}");
    assert!(rendered.contains("race-4"), "{rendered}");
    assert!(!rendered.contains("race-1"), "{rendered}");
}

#[tokio::test]
async fn message_edit_revert_cancels_compaction_before_history_seqs_move() {
    use axum::http::Method;
    use saturn::db::AgentStatus;
    use tower::ServiceExt;

    let (server, mut started, attempts) = racing_server().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "editor")
        .await
        .unwrap();
    let agent_id = agent_with_history(&state.pool).await;
    let agent = db::get_agent(&state.pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    let entries = db::get_history_entries(&state.pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let edit_seq = entries[4]["seq"].as_i64().unwrap();
    crate::common::create_test_message(&state.pool, &agent_id, "queued turn").await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let mut ctx = executor_against(state.pool.clone(), &server).await;
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), interrupt_tx.into());
    let turn = tokio::spawn({
        let pool = state.pool.clone();
        let agent_id = agent_id.clone();
        async move {
            let result = ctx.execute(agent, interrupt_rx).await;
            db::transition_turn_end_to_idle(&pool, &agent_id)
                .await
                .unwrap();
            result
        }
    });

    assert_eq!(started.recv().await, Some(1));
    let response = app
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{agent_id}/revert"),
            &cookie,
            &serde_json::json!({"from_seq": edit_seq}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    turn.await
        .unwrap()
        .expect("stop is a normal interrupted turn");
    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "only the canceled summarizer ran; no normal provider request followed"
    );

    let remaining = db::get_history_entries(&state.pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        remaining.len(),
        4,
        "revert cut uses the original stable seq"
    );
    let rendered = remaining
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("turn 0"), "{rendered}");
    assert!(!rendered.contains("turn 4"), "{rendered}");
    assert!(!rendered.contains("queued turn"), "{rendered}");
    assert_eq!(
        db::get_agent(&state.pool, &agent_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        AgentStatus::Idle
    );
}

#[tokio::test]
async fn model_change_and_termination_beat_compaction_commit() {
    for cause in [
        saturn::interrupt::InterruptCause::ModelChanged,
        saturn::interrupt::InterruptCause::Terminated,
    ] {
        let pool = test_pool().await;
        let agent_id = agent_with_history(&pool).await;
        let (server, mut started, attempts) = racing_server().await;
        let ctx = executor_against(pool.clone(), &server).await;
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        ctx.interrupt_map
            .lock()
            .unwrap()
            .insert(agent_id.clone(), tx.into());
        let interrupt_map = ctx.interrupt_map.clone();
        let task = tokio::spawn({
            let agent_id = agent_id.clone();
            async move { ctx.compact(&agent_id, 50_000, Some(&mut rx)).await }
        });

        assert_eq!(started.recv().await, Some(1));
        saturn::interrupt::signal(&interrupt_map, &agent_id, cause);
        let error = task
            .await
            .unwrap()
            .expect_err("interrupt cancels compaction");
        assert!(matches!(
            error,
            CompactionError::Interrupted { cause: got } if got == cause
        ));
        assert_eq!(attempts.lock().unwrap().len(), 1);
        let history = db::get_history_messages(&pool, &agent_id).await.unwrap();
        assert_eq!(history.len(), 6, "interrupted compaction commits nothing");
        assert!(!format!("{history:?}").contains("Context Summary"));
    }
}

#[tokio::test]
async fn provider_projection_row_count_is_not_treated_as_a_history_race() {
    use genai::chat::{ChatMessage, MessageContent, ToolCall};

    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "projection-count",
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
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user("lorem ".repeat(8_000)),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    let missing_result = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
        call_id: "missing-result".into(),
        fn_name: "bash".into(),
        fn_arguments: serde_json::json!({}),
        thought_signatures: None,
    }]));
    db::append_history_message(&pool, &agent.id, &missing_result, None, Some("self"))
        .await
        .unwrap();

    let server = anthropic_mock(summary_body()).await;
    let mut ctx = executor_against(pool.clone(), &server).await;
    ctx.context_config.compact_tail_tokens = 30_000;
    let compacted = ctx
        .compact(&agent.id, 50_000, None)
        .await
        .expect("synthetic provider repair must not alter the DB revision");
    assert_eq!(compacted.len(), 3);
    assert_eq!(compacted.last().unwrap().role, genai::chat::ChatRole::User);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn executor_retries_incompatible_edit_before_its_normal_provider_request() {
    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "same-turn-retry",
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
    for turn in 0..36 {
        db::append_history_message(
            &pool,
            &agent.id,
            &genai::chat::ChatMessage::user(format!(
                "{} historical-{turn}",
                "lorem ".repeat(2_000)
            )),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let message = crate::common::create_test_message(&pool, &agent.id, "ONLY-QUEUED-MESSAGE").await;
    let (server, mut started, attempts) = racing_server().await;
    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 100_000,
            compact_threshold: 50_000,
            compact_tail_tokens: 5_000,
        },
    );
    ctx.max_output_tokens = Some(16_000);
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let turn = tokio::spawn(async move { ctx.execute(agent, rx).await });

    assert_eq!(started.recv().await, Some(1));
    let edited =
        serde_json::to_string(&genai::chat::ChatMessage::user("EDITED-SAME-ROW-COUNT")).unwrap();
    sqlx::query(
        "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
         (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
    )
    .bind(edited)
    .bind(&message.to_agent)
    .bind(&message.to_agent)
    .execute(&pool)
    .await
    .unwrap();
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
    assert!(
        db::get_message(&pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

struct GatedSummaryProvider {
    endpoint: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    started: tokio::sync::oneshot::Receiver<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl GatedSummaryProvider {
    async fn start() -> Self {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        use tokio::sync::oneshot;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started) = oneshot::channel();
        let first_summary = Arc::new(Mutex::new(Some(started_tx)));
        let router = axum::Router::new().fallback({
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
        tokio::time::timeout(crate::common::WAIT_DEADLINE, async {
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
    use axum::http::{Method, StatusCode};
    use saturn::interrupt::InterruptCause;
    use tower::ServiceExt;

    const URGENT: &str = "urgent next turn";
    let mut provider = GatedSummaryProvider::start().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "priority-editor")
        .await
        .unwrap();
    let pool = &state.pool;
    let agent = crate::common::create_test_agent(pool, "priority-compact", None).await;
    let agent_id = &agent.id;
    // Keep the threshold above the standing tool schemas after compaction.
    for _ in 0..32 {
        db::append_history_message(
            pool,
            agent_id,
            &genai::chat::ChatMessage::user("word! ".repeat(1_000)),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let history = db::get_history_messages(pool, agent_id).await.unwrap();
    let history_tokens = saturn::context::count_history_tokens(&history);
    let ordinary =
        crate::common::create_test_message(pool, agent_id, "current ordinary turn").await;
    let claim = db::claim_idle_agent_messages(pool, agent_id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();
    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 300_000,
            // For the mid-turn case, the existing history fits, but the
            // current input and standing prompt push it over the trigger.
            compact_threshold: history_tokens + usize::from(mid_turn),
            compact_tail_tokens: 1_000,
        },
    );
    ctx.client = client_for(provider.endpoint.clone());
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let mut events = state.events.subscribe();
    let (interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    let observed = interrupt_rx.clone();
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), interrupt_tx.into());
    let turn = ctx.execute_claimed(agent.clone(), interrupt_rx, claim);
    tokio::pin!(turn);

    let release = provider.wait_for_summary(&mut turn).await;
    let entries = db::get_history_entries(pool, agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .any(|row| row["message_id"] == ordinary.id.as_str()),
        mid_turn,
        "the ordinary message is persisted before summarizing only in mid-turn compaction"
    );
    let response = app
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{agent_id}/priority"),
            &cookie,
            &serde_json::json!({"payload": URGENT}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let priority_id = crate::common::body_json(response).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(*observed.borrow(), Some(InterruptCause::PriorityMessage));
    // Give the turn a poll with priority latched while the provider is still
    // blocked. The response and the control signal cannot race each other.
    assert!(futures::poll!(&mut turn).is_pending());
    release.send(()).unwrap();
    tokio::time::timeout(crate::common::WAIT_DEADLINE, turn)
        .await
        .unwrap()
        .expect("priority ends the old turn normally after the summary commits");

    let entries = db::get_history_entries(pool, agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|row| row["origin"] == "compaction")
            .count(),
        1
    );
    let compacted = db::get_history_messages(pool, agent_id).await.unwrap();
    assert_eq!(
        drain_compaction_events(&mut events),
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
    let ordinary = db::get_message(pool, &ordinary.id).await.unwrap().unwrap();
    assert_eq!(
        ordinary.processed, mid_turn,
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
    let (tx, rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), tx.into());
    tokio::time::timeout(
        crate::common::WAIT_DEADLINE,
        ctx.execute_claimed(agent.clone(), rx, claim),
    )
    .await
    .unwrap()
    .expect("the next turn answers the priority message");

    assert!(
        db::get_message(pool, &priority_id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    let processed = std::iter::from_fn(|| events.try_recv().ok())
        .filter(
            |event| matches!(event, SystemEvent::MessageProcessed { id, .. } if id == &priority_id),
        )
        .count();
    assert_eq!(processed, 1);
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
    use saturn::interrupt::{signal, InterruptCause};

    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let before = db::get_history_entries(&pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let mut provider = GatedSummaryProvider::start().await;
    let mut ctx = executor_for(pool.clone(), MODEL, context_config());
    ctx.client = client_for(provider.endpoint.clone());
    let (tx, mut rx) = tokio::sync::watch::channel(None);
    ctx.interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), tx.into());
    let compact = ctx.compact(&agent_id, 50_000, Some(&mut rx));
    tokio::pin!(compact);

    let blocked = provider.wait_for_summary(&mut compact).await;
    signal(
        &ctx.interrupt_map,
        &agent_id,
        InterruptCause::PriorityMessage,
    );
    assert!(
        futures::poll!(&mut compact).is_pending(),
        "priority cannot end compaction"
    );
    signal(&ctx.interrupt_map, &agent_id, InterruptCause::OperatorStop);
    let error = tokio::time::timeout(crate::common::WAIT_DEADLINE, compact)
        .await
        .expect("operator stop must end compaction without waiting for the provider")
        .expect_err("operator stop cannot commit a summary");
    assert!(matches!(
        error,
        CompactionError::Interrupted {
            cause: InterruptCause::OperatorStop
        }
    ));
    assert_eq!(
        db::get_history_entries(&pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
            .await
            .unwrap(),
        before
    );
    drop(blocked);
}

#[tokio::test]
async fn stop_at_post_turn_cleanup_does_not_acknowledge_the_answered_message_twice() {
    use saturn::interrupt::InterruptCause;

    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "stop-at-ack", None).await;
    let message = crate::common::create_test_message(&pool, &agent.id, "answer once").await;
    let claim = db::claim_idle_agent_messages(&pool, &agent.id, |_, _, _| String::new())
        .await
        .unwrap()
        .unwrap();
    let provider = GatedSummaryProvider::start().await;
    let mut ctx = executor_for(pool.clone(), MODEL, context_config());
    ctx.client = client_for(provider.endpoint.clone());
    let (events, mut rx) = broadcast::channel(128);
    ctx.events = events;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (stop, interrupt_rx) = tokio::sync::watch::channel(None);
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
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(events.iter().any(
        |ev| matches!(ev, SystemEvent::AgentInterrupted { cause, .. } if cause == "operator_stop")
    ));
    assert_eq!(
        events
            .iter()
            .filter(
                |ev| matches!(ev, SystemEvent::MessageProcessed { id, .. } if *id == message.id)
            )
            .count(),
        1
    );
}

#[tokio::test]
async fn model_put_during_compaction_cancels_the_old_model_turn() {
    use axum::http::Method;
    use tower::ServiceExt;

    let (server, mut started, attempts) = racing_server().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "model-editor")
        .await
        .unwrap();
    let agent_id = agent_with_history(&state.pool).await;
    let agent = db::get_agent(&state.pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    let message =
        crate::common::create_test_message(&state.pool, &agent_id, "retry on new model").await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let mut ctx = executor_against(state.pool.clone(), &server).await;
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), interrupt_tx.into());
    let turn = tokio::spawn({
        let pool = state.pool.clone();
        let agent_id = agent_id.clone();
        async move {
            let result = ctx.execute(agent, interrupt_rx).await;
            db::transition_turn_end_to_idle(&pool, &agent_id)
                .await
                .unwrap();
            result
        }
    });

    assert_eq!(started.recv().await, Some(1));
    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{agent_id}"),
            &cookie,
            &serde_json::json!({"model":"claude-sonnet-4-6"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    turn.await
        .unwrap()
        .expect("model change is a resumable interrupt");

    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "no old-model turn request"
    );
    let current = db::get_agent(&state.pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.model.as_deref(), Some("claude-sonnet-4-6"));
    assert!(
        !db::get_message(&state.pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    let history = db::get_history_messages(&state.pool, &agent_id)
        .await
        .unwrap();
    assert!(!format!("{history:?}").contains("Context Summary"));
}

#[tokio::test]
async fn model_put_queued_first_linearizes_before_compaction_registration() {
    use axum::http::Method;
    use tower::ServiceExt;

    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "boundary-model-editor")
        .await
        .unwrap();
    let agent = crate::common::create_test_agent(&state.pool, "boundary-model", None).await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let (interrupt_tx, mut interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());

    let boundary = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent.id)
        .await
        .unwrap();
    let put = tokio::spawn({
        let app = app.clone();
        let agent_id = agent.id.clone();
        async move {
            app.oneshot(crate::common::json_req(
                Method::PUT,
                &format!("/api/v1/agents/{agent_id}"),
                &cookie,
                &serde_json::json!({"model":"claude-sonnet-4-6"}),
            ))
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let registration = tokio::spawn({
        let map = state.interrupt_map.clone();
        let agent_id = agent.id.clone();
        async move {
            saturn::interrupt::begin_compaction(&map, &agent_id)
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!put.is_finished() && !registration.is_finished());
    drop(boundary);

    let response = put.await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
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
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .model
            .as_deref(),
        Some("claude-sonnet-4-6")
    );
    drop(compaction);
}

#[tokio::test]
async fn compaction_winning_revert_boundary_remaps_the_captured_anchor() {
    use axum::http::Method;
    use tower::ServiceExt;

    let (server, mut started, attempts) = racing_server().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "late-revert-editor")
        .await
        .unwrap();
    let agent_id = agent_with_history(&state.pool).await;
    let agent = db::get_agent(&state.pool, &agent_id)
        .await
        .unwrap()
        .unwrap();
    let entries = db::get_history_entries(&state.pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let anchor_seq = entries.last().unwrap()["seq"].as_i64().unwrap();
    crate::common::create_test_message(&state.pool, &agent_id, "turn being reset").await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let mut ctx = executor_against(state.pool.clone(), &server).await;
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), interrupt_tx.into());
    let turn = tokio::spawn({
        let pool = state.pool.clone();
        let agent_id = agent_id.clone();
        async move {
            let result = ctx.execute(agent, interrupt_rx).await;
            db::transition_turn_end_to_idle(&pool, &agent_id)
                .await
                .unwrap();
            result
        }
    });

    assert_eq!(started.recv().await, Some(1));
    let boundary = saturn::interrupt::lock_finalization(&state.interrupt_map, &agent_id)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let revert = tokio::spawn({
        let app = app.clone();
        let agent_id = agent_id.clone();
        async move {
            app.oneshot(crate::common::json_req(
                Method::POST,
                &format!("/api/v1/agents/{agent_id}/revert"),
                &cookie,
                &serde_json::json!({"from_seq": anchor_seq}),
            ))
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !revert.is_finished(),
        "revert must queue behind compaction commit"
    );
    drop(boundary);

    let response = revert.await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = crate::common::body_json(response).await;
    assert!(body["deleted"].as_u64().unwrap() >= 1);
    turn.await
        .unwrap()
        .expect("compaction-first stop ends normally");
    assert_eq!(
        attempts.lock().unwrap().len(),
        1,
        "no normal request follows stop"
    );

    let history = db::get_history_messages(&state.pool, &agent_id)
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
    use axum::http::Method;
    use tower::ServiceExt;

    let (server, mut started, _attempts) = racing_server().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "summarized-anchor-editor")
        .await
        .unwrap();
    let agent_id = agent_with_history(&state.pool).await;
    let entries = db::get_history_entries(&state.pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let summarized_seq = entries.first().unwrap()["seq"].as_i64().unwrap();
    let queued =
        crate::common::create_test_message(&state.pool, &agent_id, "must remain queued").await;
    let asker = crate::common::create_test_agent(&state.pool, "anchor-asker", None).await;
    let callback = db::create_callback(
        &state.pool,
        &db::MessageSender::Agent(asker.id),
        Some(&agent_id),
        30,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent_id)
        .execute(&state.pool)
        .await
        .unwrap();

    let mut ctx = executor_against(state.pool.clone(), &server).await;
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    let (interrupt_tx, mut interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent_id.clone(), interrupt_tx.into());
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
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let revert = tokio::spawn({
        let app = app.clone();
        let agent_id = agent_id.clone();
        async move {
            app.oneshot(crate::common::json_req(
                Method::POST,
                &format!("/api/v1/agents/{agent_id}/revert"),
                &cookie,
                &serde_json::json!({"from_seq": summarized_seq}),
            ))
            .await
            .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    drop(boundary);

    let compacted = compact
        .await
        .unwrap()
        .expect("compaction wins the boundary");
    let response = revert.await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(
        crate::common::body_json(response).await["code"],
        "revert_anchor_changed"
    );
    let persisted = db::get_history_messages(&state.pool, &agent_id)
        .await
        .unwrap();
    assert_eq!(format!("{persisted:?}"), format!("{compacted:?}"));
    assert!(
        !db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert_eq!(
        db::get_callback(&state.pool, &callback.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::CallbackStatus::Pending
    );
    assert_eq!(
        db::get_agent(&state.pool, &agent_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::AgentStatus::Executing
    );
    while let Ok(event) = events.try_recv() {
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
    use axum::http::Method;
    use tower::ServiceExt;

    const NOTICE: &str = "[SYSTEM NOTICE] Your name has been changed";
    let (server, mut started, attempts) = racing_server().await;
    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "rename-operator")
        .await
        .unwrap();
    let agent = db::create_agent(
        &state.pool,
        "BeforeRename",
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
    for turn in 0..36 {
        db::append_history_message(
            &state.pool,
            &agent.id,
            &genai::chat::ChatMessage::user(format!(
                "{} historical-{turn}",
                "lorem ".repeat(2_000)
            )),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let queued =
        crate::common::create_test_message(&state.pool, &agent.id, "ONLY-QUEUED-MESSAGE").await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();

    let mut ctx = executor_for(
        state.pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 100_000,
            compact_threshold: 50_000,
            compact_tail_tokens: 5_000,
        },
    );
    ctx.max_output_tokens = Some(16_000);
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx.interrupt_map = state.interrupt_map.clone();
    ctx.events = state.events.clone();
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    state
        .interrupt_map
        .lock()
        .unwrap()
        .insert(agent.id.clone(), interrupt_tx.into());
    let mut events = state.events.subscribe();
    let agent_id = agent.id.clone();
    let turn = tokio::spawn({
        let pool = state.pool.clone();
        let agent_id = agent_id.clone();
        async move {
            let result = ctx.execute(agent, interrupt_rx).await;
            db::transition_turn_end_to_idle(&pool, &agent_id)
                .await
                .unwrap();
            result
        }
    });

    assert_eq!(started.recv().await, Some(1));
    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{agent_id}"),
            &cookie,
            &serde_json::json!({"title":"AfterRename"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        started.recv().await,
        Some(2),
        "next request is the turn, not a resummary"
    );
    turn.await.unwrap().expect("renamed turn succeeds");

    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one summary and one normal request");
    let parsed: Vec<serde_json::Value> = bodies
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .collect();
    assert_eq!(
        parsed.iter().filter(|body| body["stream"] != true).count(),
        1,
        "append-only notice must not repeat the provider summary"
    );
    assert_eq!(
        bodies[1].matches(NOTICE).count(),
        1,
        "{body}",
        body = bodies[1]
    );
    assert!(bodies[1].contains("ONLY-QUEUED-MESSAGE"));

    let entries = db::get_history_entries(&state.pool, &agent_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let rendered = entries
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(rendered.matches(NOTICE).count(), 1, "{rendered}");
    let notice_pos = rendered.find(NOTICE).unwrap();
    let queued_pos = rendered.find("ONLY-QUEUED-MESSAGE").unwrap();
    assert!(
        notice_pos < queued_pos,
        "notice order was not preserved: {rendered}"
    );
    assert!(
        db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );

    let mut notice_events = 0;
    while let Ok(event) = events.try_recv() {
        if let SystemEvent::AgentHistoryUpdated {
            agent_id: id,
            entry,
        } = event
        {
            if id == agent_id && entry.to_string().contains(NOTICE) {
                notice_events += 1;
            }
        }
    }
    assert_eq!(notice_events, 1, "rename notice event duplicated or lost");
}

#[tokio::test]
async fn rename_notice_at_commit_boundary_preserves_identity_order_and_fork_bound() {
    use axum::http::Method;
    use tower::ServiceExt;

    let (app, state) =
        crate::common::test_app_with_config_and_state(crate::common::test_config()).await;
    let cookie = crate::common::make_test_cookie(&app, "boundary-renamer")
        .await
        .unwrap();
    let parent = db::create_agent(
        &state.pool,
        "BoundaryBefore",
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
    for turn in 0..4 {
        db::append_history_message(
            &state.pool,
            &parent.id,
            &genai::chat::ChatMessage::assistant(format!("old-{turn}")),
            None,
            Some("self"),
        )
        .await
        .unwrap();
    }
    let snapshot = db::get_history_snapshot(&state.pool, &parent.id)
        .await
        .unwrap()
        .unwrap();
    let tail_start_seq = snapshot.revision.own_seq_at(3).unwrap();

    let response = app
        .oneshot(crate::common::json_req(
            Method::PUT,
            &format!("/api/v1/agents/{}", parent.id),
            &cookie,
            &serde_json::json!({"title":"BoundaryAfter"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    type StoredRow = (i64, String, String, Option<String>, Option<String>, i64);
    type ReinsertedRow = (String, String, Option<String>, Option<String>, i64);
    let mut appended: StoredRow = sqlx::query_as(
        "SELECT rowid, id, message_json, message_id, from_label, created_at
         FROM agent_history WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&parent.id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_history SET message_id = 'notice-link' WHERE rowid = ?")
        .bind(appended.0)
        .execute(&state.pool)
        .await
        .unwrap();
    appended.3 = Some("notice-link".to_string());
    let fork = db::create_ephemeral_agent(
        &state.pool,
        "boundary-fork",
        None,
        None,
        None,
        None,
        None,
        None,
        &parent.id,
        Some(appended.0),
    )
    .await
    .unwrap();

    let reconciled = db::commit_history_compaction(
        &state.pool,
        &snapshot.revision,
        &genai::chat::ChatMessage::assistant("boundary summary"),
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
    .fetch_all(&state.pool)
    .await
    .unwrap();
    assert_eq!(after.len(), 3, "summary, original tail, appended notice");
    assert_eq!(
        after.last().unwrap(),
        &(appended.1, appended.2, appended.3, appended.4, appended.5),
        "append identity, JSON, linkage, label, or timestamp changed"
    );
    let fork_view = db::get_history_messages(&state.pool, &fork.id)
        .await
        .unwrap();
    let rendered = format!("{fork_view:?}");
    assert!(rendered.contains("boundary summary"), "{rendered}");
    assert!(rendered.contains("old-3"), "{rendered}");
    assert!(rendered.contains("BoundaryBefore"), "{rendered}");
    assert!(rendered.contains("BoundaryAfter"), "{rendered}");
}

#[tokio::test]
async fn post_commit_oversized_append_reenters_guard_before_bounded_normal_request() {
    let (server, mut started, attempts) = racing_server().await;
    let pool = test_pool().await;
    let agent = db::create_agent(
        &pool,
        "oversized-late-suffix",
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
    db::append_history_message(
        &pool,
        &agent.id,
        &genai::chat::ChatMessage::user("lorem ".repeat(2_000)),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    let threshold = saturn::context::count_history_tokens(&history) + 1;
    crate::common::create_test_message(&pool, &agent.id, "ordinary turn").await;
    sqlx::query("UPDATE agents SET status = 'executing' WHERE id = ?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();

    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 100_000,
            compact_threshold: threshold,
            compact_tail_tokens: 1_000,
        },
    );
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (_interrupt_tx, interrupt_rx) = tokio::sync::watch::channel(None);
    let agent_id = agent.id.clone();
    let turn = tokio::spawn(async move { ctx.execute(agent, interrupt_rx).await });

    assert_eq!(started.recv().await, Some(1));
    // The in-memory test DB has one pooled connection. Hold it until the first
    // commit is queued, then queue the append behind commit but ahead of the
    // authoritative post-commit reload: returned append metadata is zero,
    // while the actual reloaded history includes this oversized row.
    let held = pool.acquire().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let append = tokio::spawn({
        let pool = pool.clone();
        let agent_id = agent_id.clone();
        async move {
            db::append_history_message(
                &pool,
                &agent_id,
                &genai::chat::ChatMessage::user("late ".repeat(threshold + 1_000)),
                None,
                Some("system"),
            )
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
        .map(|body| serde_json::from_str::<serde_json::Value>(body).unwrap())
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
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();
    assert!(
        format!("{history:?}").contains("normal answer"),
        "bounded recovery must retain the actual provider answer"
    );
}

#[tokio::test]
async fn compacted_unanswered_tool_history_redispatches_and_fork_answers_only_model_text() {
    use genai::chat::{ChatMessage, ChatRole, MessageContent, ToolCall, ToolResponse};
    type HistoryIdentity = (String, Option<String>, Option<String>, i64, i64);
    for (is_fork, has_result) in [(false, true), (false, false), (true, true), (true, false)] {
        let pool = test_pool().await;
        let source = crate::common::create_test_agent(&pool, "source", None).await;
        let (agent, callback) = if is_fork {
            let fork = db::create_ephemeral_agent(
                &pool, "fork", None, None, None, None, None, None, &source.id, None,
            )
            .await
            .unwrap();
            let callback = db::create_callback(
                &pool,
                &db::MessageSender::Agent(source.id.clone()),
                Some(&fork.id),
                60,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            db::set_agent_spawn_callback_id(&pool, &fork.id, &callback.id)
                .await
                .unwrap();
            (
                db::get_agent(&pool, &fork.id).await.unwrap().unwrap(),
                Some(callback),
            )
        } else {
            (source.clone(), None)
        };
        let message =
            crate::common::create_test_message(&pool, &agent.id, "finish the operation").await;
        db::append_history_message(
            &pool,
            &agent.id,
            &ChatMessage::user("finish the operation"),
            Some(&message.id),
            Some("user:u1:Test"),
        )
        .await
        .unwrap();
        let calls = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
            call_id: "historical".into(),
            fn_name: "send_message".into(),
            fn_arguments: serde_json::json!({"to_agent":source.id, "payload":"already performed"}),
            thought_signatures: None,
        }]));
        db::append_history_message(&pool, &agent.id, &calls, None, Some("self"))
            .await
            .unwrap();
        if has_result {
            db::append_history_message(
                &pool,
                &agent.id,
                &ChatMessage::from(ToolResponse::new(
                    "historical",
                    r#"{"status":"sent","message_id":"already-sent"}"#,
                )),
                None,
                Some("self"),
            )
            .await
            .unwrap();
        }
        let (server, _started, attempts) = racing_server().await;
        let mut ctx = executor_for(pool.clone(), MODEL, context_config());
        ctx.client = client_for(format!("{}/", server.uri()));
        ctx.provider_keys.write().unwrap().set(
            saturn::provider_keys::ProviderName::Anthropic,
            "test-key".into(),
        );
        let before: Vec<HistoryIdentity> = sqlx::query_as(
            "SELECT id, message_id, from_label, created_at, rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid"
        ).bind(&agent.id).fetch_all(&pool).await.unwrap();
        let projected = ctx.compact(&agent.id, 600_000, None).await.unwrap();
        assert!(
            attempts.lock().unwrap().is_empty(),
            "projection-only path needs no provider summary"
        );
        assert_eq!(projected.last().unwrap().role, ChatRole::User);
        assert!(db::has_history_for_message(&pool, &agent.id, &message.id)
            .await
            .unwrap());
        let after: Vec<HistoryIdentity> = sqlx::query_as(
            "SELECT id, message_id, from_label, created_at, rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid"
        ).bind(&agent.id).fetch_all(&pool).await.unwrap();
        for (original, retained) in before.iter().zip(after.iter().skip(1)) {
            assert_eq!(
                (&original.0, &original.1, &original.2, original.3),
                (&retained.0, &retained.1, &retained.2, retained.3)
            );
            assert!(retained.4 > original.4);
        }
        let (_tx, rx) = tokio::sync::watch::channel(None);
        ctx.execute(agent.clone(), rx).await.unwrap();
        let bodies = attempts.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            1,
            "unanswered projected history must request the model"
        );
        let request: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(request["stream"], true);
        assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap())
            .all(|p| p["type"] == "text"));
        assert!(
            db::get_message(&pool, &message.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        if let Some(callback) = callback {
            let settled = db::get_callback(&pool, &callback.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(settled.status, db::CallbackStatus::Fulfilled);
            assert_eq!(settled.response_payload.as_deref(), Some("normal answer"));
            let inbox = db::get_agent_inbox(&pool, &source.id, false).await.unwrap();
            assert_eq!(
                inbox.len(),
                1,
                "only callback answer, never historical side-effect replay"
            );
        } else {
            assert!(db::get_agent_inbox(&pool, &source.id, false)
                .await
                .unwrap()
                .is_empty());
        }
    }
}

#[tokio::test]
async fn bounded_boundary_projection_reaches_the_next_provider_request() {
    use genai::chat::{ChatMessage, MessageContent, ToolCall, ToolResponse};
    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "bounded-request", None).await;
    // Normal-sized parts retain the original aggregate token pressure; a
    // single giant part is now archived by ingress before compaction.
    for tokens in [20_000, 20_000, 20_000, 20_000, 16_729] {
        db::append_history_message(
            &pool,
            &agent.id,
            &ChatMessage::user(" x".repeat(tokens)),
            None,
            Some("user"),
        )
        .await
        .unwrap();
    }
    let calls = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
        call_id: "large".into(),
        fn_name: "read_file".into(),
        fn_arguments: serde_json::json!({"path":"large.txt"}),
        thought_signatures: None,
    }]));
    db::append_history_message(&pool, &agent.id, &calls, None, Some("self"))
        .await
        .unwrap();
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::from(ToolResponse::new(
            "large",
            serde_json::json!({"content":" z".repeat(550_000),"file_hash":"abc"}).to_string(),
        )),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let message =
        crate::common::create_test_message(&pool, &agent.id, "continue after the read").await;
    let (server, _started, attempts) = racing_server().await;
    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 1_000_000,
            compact_threshold: 90_000,
            compact_tail_tokens: 60_000,
        },
    );
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let raw_tokens = saturn::context::count_history_tokens(
        &db::get_history_messages(&pool, &agent.id).await.unwrap(),
    );
    assert!(raw_tokens > 600_000);
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute(agent.clone(), rx).await.unwrap();
    let bodies = attempts.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "summary then exactly one normal request");
    let next: Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(next["stream"], true);
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(history[1].role, genai::chat::ChatRole::User);
    assert_eq!(
        saturn::context::count_history_tokens(&history[1..history.len() - 2]),
        60_000
    );
    assert!(history[0].content.parts().iter().any(|p| p
        .as_text()
        .is_some_and(|t| t.starts_with("[COMPACTED HISTORY - "))));
    let assembled_tokens = saturn::context::count_tokens(&next.to_string());
    assert!(assembled_tokens < 600_000);
    assert!(
        db::get_message(&pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    eprintln!("raw={raw_tokens} retained=60000 stored_summary={} assembled_wire_estimate={assembled_tokens}",saturn::context::count_history_tokens(&history[..1]));
}

#[tokio::test]
async fn dense_small_tools_compact_within_the_provider_window() {
    use genai::chat::{ChatMessage, MessageContent, ToolCall, ToolResponse};
    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "dense-small", None).await;
    for i in 0..1_500 {
        let id = format!("tiny-{i}");
        let call = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
            call_id: id.clone(),
            fn_name: "bash".into(),
            fn_arguments: serde_json::json!({"command":"true"}),
            thought_signatures: None,
        }]));
        db::append_history_message(&pool, &agent.id, &call, None, Some("self"))
            .await
            .unwrap();
        db::append_history_message(
            &pool,
            &agent.id,
            &ChatMessage::from(ToolResponse::new(
                id,
                r#"{"exit_code":0,"stdout":"","stderr":""}"#,
            )),
            None,
            Some("self"),
        )
        .await
        .unwrap();
    }
    let queued =
        crate::common::create_test_message(&pool, &agent.id, "continue after the commands").await;
    let (server, _started, attempts) = racing_server().await;
    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 60_000,
            compact_threshold: 30_000,
            compact_tail_tokens: 3_000,
        },
    );
    ctx.max_output_tokens = Some(2_000);
    ctx.client = client_for(format!("{}/", server.uri()));
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "test-key".into(),
    );
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute(agent.clone(), rx).await.unwrap();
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
        eprintln!("dense request input={tokens} reserved_output={output}");
    }
    assert!(
        db::get_message(&pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

#[tokio::test]
async fn oversized_summary_input_is_preserved_before_provider_dispatch() {
    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "input-budget", None).await;
    db::append_history_message(
        &pool,
        &agent.id,
        &genai::chat::ChatMessage::user(" x".repeat(20_000)),
        None,
        Some("user"),
    )
    .await
    .unwrap();
    let before = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    let (server, _started, attempts) = racing_server().await;
    let mut ctx = executor_for(
        pool.clone(),
        MODEL,
        saturn::config::ContextConfig {
            max_tokens: 20_000,
            compact_threshold: 10_000,
            compact_tail_tokens: 1_000,
        },
    );
    ctx.max_output_tokens = Some(2_000);
    ctx.client = client_for(format!("{}/", server.uri()));
    let bounded = ctx.compact(&agent.id, 20_000, None).await.unwrap();
    assert!(serde_json::to_string(&bounded)
        .unwrap()
        .contains("Bounded context excerpt"));
    assert!(attempts.lock().unwrap().is_empty());
    assert_ne!(
        before,
        db::get_own_history_rowids(&pool, &agent.id).await.unwrap()
    );
    assert!(std::fs::read_dir(ctx.workspace_dir.as_ref().unwrap())
        .unwrap()
        .any(
            |entry| std::fs::read_to_string(entry.unwrap().path()).unwrap() == " x".repeat(20_000)
        ));
    let (_tx, mut rx) =
        tokio::sync::watch::channel(Some(saturn::interrupt::InterruptCause::OperatorStop));
    assert!(matches!(
        ctx.compact(&agent.id, 20_000, Some(&mut rx)).await,
        Err(CompactionError::Interrupted {
            cause: saturn::interrupt::InterruptCause::OperatorStop
        })
    ));
    assert!(attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn summary_retries_use_the_same_request_and_stop_on_the_fourth_failure() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let server = MockServer::start().await;
    let count = Arc::new(AtomicUsize::new(0));
    let attempts = count.clone();
    Mock::given(method("POST")).respond_with(move |_: &wiremock::Request| {
        let number = attempts.fetch_add(1, Ordering::SeqCst);
        match number {
            0 => ResponseTemplate::new(400),
            1 => ResponseTemplate::new(200).set_body_json(refusal_body()),
            2 => ResponseTemplate::new(200).set_body_json(serde_json::json!({"type":"message","role":"assistant","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":0}})),
            _ => ResponseTemplate::new(503),
        }
    }).mount(&server).await;
    let ctx = executor_against(pool.clone(), &server).await;
    let (_tx, mut rx) =
        tokio::sync::watch::channel(Some(saturn::interrupt::InterruptCause::PriorityMessage));
    let result = ctx.compact(&agent_id, 50_000, Some(&mut rx)).await;
    assert!(matches!(result, Err(CompactionError::Llm(_))));
    assert_eq!(count.load(Ordering::SeqCst), 4);
    let requests = server.received_requests().await.unwrap();
    for request in &requests[1..] {
        assert_eq!(request.body, requests[0].body);
    }
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();
    assert!(!format!("{history:?}").contains("COMPACTED HISTORY"));
}

#[tokio::test]
async fn summary_and_turn_errors_cannot_multiply_the_retry_budget() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let server = MockServer::start().await;
    let summaries = Arc::new(AtomicUsize::new(0));
    let turns = Arc::new(AtomicUsize::new(0));
    let (summary_count, turn_count) = (summaries.clone(), turns.clone());
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["stream"] == true {
                turn_count.fetch_add(1, Ordering::SeqCst);
            } else if summary_count.fetch_add(1, Ordering::SeqCst) >= 2 {
                return ResponseTemplate::new(200).set_body_json(summary_body());
            }
            ResponseTemplate::new(503)
                .set_body_json(serde_json::json!({"error":{"message":"fixture"}}))
        })
        .mount(&server)
        .await;
    let pool = test_pool().await;
    let agent_id = agent_with_history(&pool).await;
    let agent = db::get_agent(&pool, &agent_id).await.unwrap().unwrap();
    let message =
        crate::common::create_test_message(&pool, &agent_id, "answer after compaction").await;
    let mut ctx = executor_against(pool.clone(), &server).await;
    ctx.context_config.max_tokens = 1_000_000;
    ctx.context_config.compact_threshold = 20_000;
    ctx.skills_config.enabled = false;
    ctx.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "fixture".into(),
    );
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let error = ctx.execute(agent, rx).await.unwrap_err();
    assert!(
        matches!(error, saturn::executor::ExecutorError::Llm(_)),
        "{error:?}"
    );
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
    assert!(
        !db::get_message(&pool, &message.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[1].body, requests[2].body);
    assert_eq!(requests[3].body, requests[4].body);
}

#[tokio::test]
async fn compaction_keeps_its_own_budget_under_a_small_user_limit() {
    let pool = test_pool().await;
    let mut ctx = executor_for(pool, MODEL, context_config());
    ctx.max_output_override = Some(4_000);
    assert_eq!(
        ctx.chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
            .max_tokens,
        Some(4_000)
    );
    assert_eq!(ctx.compaction_chat_options().max_tokens, Some(32_000));
}

#[tokio::test]
async fn a_user_limit_never_exceeds_the_reported_cap() {
    let pool = test_pool().await;
    let mut ctx = executor_for(pool, "claude-haiku-4-5", context_config());
    ctx.max_output_tokens = Some(64_000);
    ctx.max_output_override = Some(100_000);
    assert_eq!(
        ctx.chat_options(saturn::executor::TURN_MAX_OUTPUT_TOKENS)
            .max_tokens,
        Some(64_000)
    );
}

#[test]
fn thin_headroom_leaves_a_reported_cap_to_the_provider_default() {
    use saturn::executor::{output_reservation, OutputLimits, OutputPurpose};
    let limits = |context: &saturn::config::ContextConfig| {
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
            saturn::executor::TURN_MAX_OUTPUT_TOKENS,
        )
    };
    let roomy = saturn::config::ContextConfig {
        max_tokens: 1_000_000,
        compact_threshold: 800_000,
        compact_tail_tokens: 30_000,
    };
    assert_eq!(limits(&roomy), Some(65_536));
    let tight = saturn::config::ContextConfig {
        max_tokens: 1_000_000,
        compact_threshold: 990_000,
        compact_tail_tokens: 30_000,
    };
    assert_eq!(limits(&tight), None, "1K-ish replies would truncate");
}
