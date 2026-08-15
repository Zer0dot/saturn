//! Compaction must reach the provider with the same options the turn uses:
//! the refusal fallback classifier models need, and an explicit `max_tokens`
//! (Anthropic counts `input + max_tokens` against the context window, so the
//! adapter's 64K/128K default silently eats the headroom compaction needs).
//! Every attempt must also land exactly one terminal SSE event.

use saturn::context::{compact_history, CompactionError};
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

/// Agent whose history clears `MIN_PRETAIL_TOKENS` (4k). The rows total well
/// under the 30k tail budget, so this exercises the WholeReplace strategy.
async fn agent_with_history(pool: &sqlx::SqlitePool) -> String {
    let agent = db::create_agent(pool, "compactee", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let filler = "lorem ipsum dolor sit amet ".repeat(400);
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

async fn sent_request_body(server: &MockServer) -> Value {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "compaction should issue exactly one call");
    serde_json::from_slice(&reqs[0].body).unwrap()
}

#[tokio::test]
async fn compaction_request_carries_refusal_fallback_and_bounded_max_tokens() {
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
        None,
        &compaction_options(),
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
        None,
        &compaction_options(),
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
        None,
        &compaction_options(),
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
    let pool = test_pool().await;
    let (tx, mut rx) = broadcast::channel(64);

    // Success rewrites history and reports the summary length.
    let agent_id = agent_with_history(&pool).await;
    let ok_server = anthropic_mock(summary_body()).await;
    compact_history(
        &pool,
        &agent_id,
        MODEL,
        &client_for(format!("{}/", ok_server.uri())),
        &tx,
        30_000,
        None,
        &compaction_options(),
    )
    .await
    .unwrap();
    assert_eq!(
        drain_compaction_events(&mut rx),
        vec!["completed:27".to_string()],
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
        None,
        &compaction_options(),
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
        None,
        &compaction_options(),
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
    assert_eq!(after.len(), before.len(), "history must survive intact");
}

/// Minimal executor; only the options builders are exercised here.
fn executor_for(
    pool: sqlx::SqlitePool,
    model: &str,
    cfg: saturn::config::ContextConfig,
) -> saturn::executor::ExecutorContext {
    let config = saturn::config::Config::default();
    let sandbox = std::sync::Arc::new(
        saturn::tools::sandbox::SandboxPolicy::from_config(&config.tools.sandbox).unwrap(),
    );
    saturn::executor::ExecutorContext {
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
        }),
        workspace_dir: None,
        shared_dir: None,
        credential_key: crate::common::test_credential_key(),
        mcp: saturn::mcp::McpSupervisor::new(
            pool,
            saturn::mcp::McpSpawnConfig {
                sandbox: saturn::tools::sandbox::SandboxPolicy::from_config(&config.tools.sandbox)
                    .unwrap(),
                run_as_user: None,
            },
        ),
        interrupt_map: crate::common::empty_interrupt_map(),
        provider_keys: std::sync::Arc::new(std::sync::RwLock::new(Default::default())),
        models_overrides: std::sync::Arc::new(std::sync::RwLock::new(Default::default())),
        scout_tracker: saturn::skills::scout::new_tracker(),
        skills_prompt_cache: saturn::skills::prompt_cache::new_cache(),
        sync_parked: saturn::skills::sync_wait::new_parked(),
        watcher_runtime: saturn::watcher::WatcherRuntime::new(),
        github_config: config.github.clone(),
        github_token_cache: saturn::github_app::GithubTokenCache::new(),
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
        None,
        &compaction_options(),
    )
    .await
    .expect_err("a blank summary is not a summary");

    assert!(matches!(err, CompactionError::NoSummary), "got {err:?}");
    let after = db::get_history_messages(&pool, &agent_id).await.unwrap();
    assert_eq!(after.len(), before.len(), "history must survive intact");
}

/// Executor whose compaction call hits `server`, with a low enough threshold
/// that any history trips it.
async fn executor_against(pool: sqlx::SqlitePool, server: &MockServer) -> ExecutorContext {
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
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();

    ctx.compact(&agent_id, 50_000, Some(&history))
        .await
        .expect_err("refusal");
    assert_eq!(
        drain_compaction_events(&mut rx),
        vec!["started".to_string(), "failed".to_string()]
    );

    let ok_server = anthropic_mock(summary_body()).await;
    let ok_ctx = executor_against(pool.clone(), &ok_server).await;
    let mut ok_rx = ok_ctx.events.subscribe();
    let history = db::get_history_messages(&pool, &agent_id).await.unwrap();
    ok_ctx
        .compact(&agent_id, 50_000, Some(&history))
        .await
        .expect("summary");
    assert_eq!(
        drain_compaction_events(&mut ok_rx),
        vec!["started".to_string(), "completed:27".to_string()]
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
        .pre_turn_compaction(&agent_id, history, 50_000)
        .await
        .expect_err("a refusal cannot be retried into success");
    assert!(
        matches!(err, saturn::executor::ExecutorError::Compaction(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_transient_compaction_failure_lets_the_turn_proceed() {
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
    let len = history.len();

    let kept = ctx
        .pre_turn_compaction(&agent_id, history, 50_000)
        .await
        .expect("a transient failure must not halt the turn");
    assert_eq!(kept.len(), len, "the turn proceeds on uncompacted history");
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
async fn non_anthropic_models_get_no_reservation() {
    // Only Anthropic counts `input + max_tokens` against the window; sending
    // one to DeepSeek exceeds its own output cap and 400s.
    let pool = test_pool().await;
    let ctx = executor_for(pool, "openai::kimi-k2.6", context_config());
    assert_eq!(ctx.compaction_chat_options().max_tokens, None);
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
