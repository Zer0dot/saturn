//! Re-dispatch of a message whose batch a prior attempt fully persisted AND
//! answered (halt/crash struck between the history writes and
//! mark-processed) must not call the LLM: the request would end with the
//! stored assistant answer — Anthropic's prefill 400 — and produce a
//! spurious extra turn. The executor marks it processed and ends.

use std::sync::Arc;

use genai::chat::ChatMessage;
use saturn::config::{Config, ResolvedTiers};
use saturn::db;
use saturn::executor::ExecutorContext;
use saturn::tools::protected::ProtectedPaths;
use saturn::tools::sandbox::SandboxPolicy;

use crate::common::{create_test_agent, create_test_message, test_pool};

fn test_tiers(model: &str) -> ResolvedTiers {
    ResolvedTiers {
        cheap: model.to_string(),
        normal: model.to_string(),
        powerful: model.to_string(),
        default_model: model.to_string(),
        cheap_alias: model.to_string(),
        normal_alias: model.to_string(),
        powerful_alias: model.to_string(),
        default_tier: "normal".to_string(),
        reasoning_effort: "off".to_string(),
        efforts: Default::default(),
    }
}

/// Minimal executor wired to a mock LLM endpoint that must never be hit.
pub(super) fn executor_for(
    pool: sqlx::SqlitePool,
    endpoint: String,
    model: &str,
) -> ExecutorContext {
    let config = Config::default();
    let resolver = genai::resolver::ServiceTargetResolver::from_resolver_fn(
        move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(endpoint.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        },
    );
    let client = genai::Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .expect("genai client builds");
    let sandbox =
        Arc::new(SandboxPolicy::from_config(&config.tools.sandbox).expect("sandbox policy"));
    ExecutorContext {
        pool: pool.clone(),
        model: Arc::new(model.to_string()),
        reasoning_effort: Arc::new("off".to_string()),
        tools_config: config.tools.clone(),
        workspace_config: config.workspace.clone(),
        mcp_config: config.mcp.clone(),
        limits_config: config.limits.clone(),
        skills_config: config.skills.clone(),
        api_config: config.api.clone(),
        context_config: config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: config.uploads.dir.clone(),
        events: tokio::sync::broadcast::channel(64).0,
        sandbox: sandbox.clone(),
        protected_paths: Arc::new(ProtectedPaths::from_config(&[])),
        client,
        resolved_tiers: Arc::new(test_tiers(model)),
        workspace_dir: None,
        shared_dir: None,
        credential_key: crate::common::test_credential_key(),
        mcp: saturn::mcp::McpSupervisor::new(
            pool,
            saturn::mcp::McpSpawnConfig {
                sandbox: SandboxPolicy::from_config(&config.tools.sandbox).expect("sandbox"),
                run_as_user: None,
                ..Default::default()
            },
        ),
        interrupt_map: crate::common::empty_interrupt_map(),
        provider_keys: Arc::new(std::sync::RwLock::new(Default::default())),
        models_overrides: Arc::new(std::sync::RwLock::new(Default::default())),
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
    }
}

#[tokio::test]
async fn later_delivery_defeats_the_skip() {
    // The trailing assistant answer belongs to an urgency-jumped priority
    // message delivered AFTER this batch — it did not answer the batch.
    // The executor must run the LLM (here: fail against the empty mock)
    // rather than silently consuming the message as answered.
    let pool = test_pool().await;
    let server = wiremock::MockServer::start().await;
    let agent = create_test_agent(&pool, "noskip-agent", None).await;
    let stale = create_test_message(&pool, &agent.id, "original question").await;
    let priority = create_test_message(&pool, &agent.id, "urgent interjection").await;

    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user("original question"),
        Some(&stale.id),
        Some("user:u1:Test"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user("urgent interjection"),
        Some(&priority.id),
        Some("user:u1:Test"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::assistant("answer to the interjection"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::mark_messages_processed(&pool, std::slice::from_ref(&priority.id))
        .await
        .unwrap();

    assert!(
        db::has_delivery_after_batch(&pool, &agent.id, std::slice::from_ref(&stale.id))
            .await
            .unwrap(),
        "priority delivery after the batch must register"
    );
    assert!(
        !db::has_delivery_after_batch(&pool, &agent.id, std::slice::from_ref(&priority.id))
            .await
            .unwrap(),
        "nothing was delivered after the priority message"
    );

    let ctx = executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    );
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let result = ctx.execute(agent.clone(), rx).await;
    assert!(
        result.is_err(),
        "executor must attempt the LLM (empty mock → error), not skip"
    );
    assert!(
        !server.received_requests().await.unwrap().is_empty(),
        "an LLM request must have been issued"
    );
    let processed: i64 = sqlx::query_scalar("SELECT processed FROM messages WHERE id = ?")
        .bind(&stale.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(processed, 0, "the stale message must stay unconsumed");
}

#[tokio::test]
async fn answered_redispatch_skips_llm_and_marks_processed() {
    let pool = test_pool().await;
    let server = wiremock::MockServer::start().await;
    let agent = create_test_agent(&pool, "skip-agent", None).await;
    let message = create_test_message(&pool, &agent.id, "what is 2+2?").await;

    // Prior attempt persisted the user turn (idempotency anchor) and a
    // complete answer, then died before mark-processed.
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user("what is 2+2?"),
        Some(&message.id),
        Some("user:u1:Test"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::assistant("4"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    // Ollama-adapter model: passes the BYOK gate without a provider key.
    let ctx = executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    );
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute(agent.clone(), rx)
        .await
        .expect("skip path must complete cleanly");

    let processed: i64 = sqlx::query_scalar("SELECT processed FROM messages WHERE id = ?")
        .bind(&message.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(processed, 1, "message must be consumed without an LLM call");
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no LLM request may be issued for an already-answered batch"
    );

    // No new rows: the stored answer stands as-is.
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(history.len(), 2, "skip must not append history rows");
}

/// A fork's ask is settled by the executor, not by the fork — including on
/// the re-dispatch fast path, where a prior attempt persisted the answer but
/// died before delivering it. Without this the asker waits forever.
#[tokio::test]
async fn redispatch_of_an_answered_fork_still_delivers_its_answer() {
    let pool = test_pool().await;
    let server = wiremock::MockServer::start().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let target = create_test_agent(&pool, "target", None).await;
    let fork = db::create_ephemeral_agent(
        &pool,
        &target.title,
        None,
        None,
        None,
        None,
        None,
        None,
        &target.id,
        None,
    )
    .await
    .unwrap();
    let callback = db::create_callback(
        &pool,
        db::NewCallback {
            question: Some("where are the tapes?"),
            ..db::NewCallback::new(
                &db::MessageSender::Agent(asker.id.clone()),
                Some(&fork.id),
                60,
            )
        },
    )
    .await
    .unwrap();
    db::set_agent_spawn_callback_id(&pool, &fork.id, &callback.id)
        .await
        .unwrap();
    let message = create_test_message(&pool, &fork.id, "where are the tapes?").await;

    // Prior attempt persisted the question and the fork's answer, then died.
    db::append_history_message(
        &pool,
        &fork.id,
        &ChatMessage::user("where are the tapes?"),
        Some(&message.id),
        Some("user:u1:Test"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &pool,
        &fork.id,
        &ChatMessage::assistant("in the basement"),
        None,
        Some("self"),
    )
    .await
    .unwrap();

    let ctx = executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    );
    let fork = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(None);
    ctx.execute(fork.clone(), rx)
        .await
        .expect("skip path must complete cleanly");

    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no LLM request may be issued for an already-answered batch"
    );
    let resolved = db::get_callback(&pool, &callback.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        resolved.status,
        db::CallbackStatus::Fulfilled,
        "the executor must settle the fork's ask"
    );
    assert_eq!(
        resolved.response_payload.as_deref(),
        Some("in the basement")
    );
    let reaped = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
    assert_eq!(reaped.status, db::AgentStatus::Terminated);
}
