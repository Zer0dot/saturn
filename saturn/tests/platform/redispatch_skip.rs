//! Re-dispatch of a message whose batch a prior attempt fully persisted AND
//! answered (halt/crash struck between the history writes and
//! mark-processed) must not call the LLM: the request would end with the
//! stored assistant answer — Anthropic's prefill 400 — and produce a
//! spurious extra turn. The executor marks it processed and ends.

use std::sync::Arc;

use genai::chat::{ChatMessage, ChatRole};
use saturn::config::{Config, ResolvedTiers};
use saturn::db;
use saturn::events::EventBus;
use saturn::executor::ExecutorContext;
use saturn::tools::protected::ProtectedPaths;
use saturn::tools::sandbox::SandboxPolicy;
use sqlx::SqlitePool;
use wiremock::MockServer;

use crate::common::{
    agent_row, ask_callback, callback_row, create_test_agent, create_test_message, fork,
    llm_client, run_turn, say, scalar, test_pool,
};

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

/// Executor over a bare `pool` with every tier pinned to `model`, no stored
/// provider keys, and every provider call sent to `endpoint`.
pub(super) fn executor_for(pool: SqlitePool, endpoint: String, model: &str) -> ExecutorContext {
    let config = Config::default();
    let sandbox = || SandboxPolicy::from_config(&config.tools.sandbox).expect("sandbox policy");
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
        events: EventBus::channel(64).0,
        sandbox: Arc::new(sandbox()),
        protected_paths: Arc::new(ProtectedPaths::from_config(&[])),
        client: llm_client(&endpoint),
        resolved_tiers: Arc::new(test_tiers(model)),
        workspace_dir: None,
        shared_dir: None,
        credential_key: crate::common::test_credential_key(),
        mcp: saturn::mcp::McpSupervisor::new(
            pool,
            saturn::mcp::McpSpawnConfig {
                sandbox: sandbox(),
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

/// [`executor_for`] on an Ollama-adapter model, which passes the BYOK gate
/// without a provider key.
pub(super) fn ollama_executor(pool: &SqlitePool, server: &MockServer) -> ExecutorContext {
    executor_for(
        pool.clone(),
        format!("{}/", server.uri()),
        "ollama::llama3.2",
    )
}

/// What a prior attempt persisted before dying: each message as the user row
/// anchored to its id, then `answer` as the assistant's reply.
async fn persisted_answer(pool: &SqlitePool, agent_id: &str, asked: &[&db::Message], answer: &str) {
    for message in asked {
        let user = ChatMessage::user(message.payload.as_str());
        db::append_history_message(
            pool,
            agent_id,
            &user,
            Some(&message.id),
            Some("user:u1:Test"),
        )
        .await
        .unwrap();
    }
    say(pool, agent_id, ChatRole::Assistant, answer).await;
}

async fn processed(pool: &SqlitePool, message_id: &str) -> i64 {
    let sql = "SELECT processed FROM messages WHERE id = ?";
    scalar(pool, sql, &[message_id]).await
}

/// The trailing assistant answer belongs to an urgency-jumped priority
/// message delivered AFTER this batch — it did not answer the batch. The
/// executor must run the LLM (here: fail against the empty mock) rather than
/// silently consuming the message as answered.
#[tokio::test]
async fn later_delivery_defeats_the_skip() {
    let pool = test_pool().await;
    let server = MockServer::start().await;
    let agent = create_test_agent(&pool, "noskip-agent", None).await;
    let stale = create_test_message(&pool, &agent.id, "original question").await;
    let priority = create_test_message(&pool, &agent.id, "urgent interjection").await;
    persisted_answer(
        &pool,
        &agent.id,
        &[&stale, &priority],
        "answer to the interjection",
    )
    .await;
    db::mark_messages_processed(&pool, std::slice::from_ref(&priority.id))
        .await
        .unwrap();

    for (batch, expected, why) in [
        (
            &stale,
            true,
            "priority delivery after the batch must register",
        ),
        (
            &priority,
            false,
            "nothing was delivered after the priority message",
        ),
    ] {
        let after = db::has_delivery_after_batch(&pool, &agent.id, std::slice::from_ref(&batch.id));
        assert_eq!(after.await.unwrap(), expected, "{why}");
    }

    let (_tx, rx) = tokio::sync::watch::channel(None);
    let result = ollama_executor(&pool, &server).execute(agent, rx).await;
    assert!(
        result.is_err(),
        "executor must attempt the LLM (empty mock → error), not skip"
    );
    assert!(
        !server.received_requests().await.unwrap().is_empty(),
        "an LLM request must have been issued"
    );
    assert_eq!(
        processed(&pool, &stale.id).await,
        0,
        "the stale message must stay unconsumed"
    );
}

#[tokio::test]
async fn answered_redispatch_skips_llm_and_marks_processed() {
    let pool = test_pool().await;
    let server = MockServer::start().await;
    let agent = create_test_agent(&pool, "skip-agent", None).await;
    let message = create_test_message(&pool, &agent.id, "what is 2+2?").await;
    persisted_answer(&pool, &agent.id, &[&message], "4").await;

    run_turn(&ollama_executor(&pool, &server), &agent).await;

    assert_eq!(
        processed(&pool, &message.id).await,
        1,
        "message must be consumed without an LLM call"
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no LLM request may be issued for an already-answered batch"
    );
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(history.len(), 2, "skip must not append history rows");
}

/// A fork's ask is settled by the executor, not by the fork — including on
/// the re-dispatch fast path, where a prior attempt persisted the answer but
/// died before delivering it. Without this the asker waits forever.
#[tokio::test]
async fn redispatch_of_an_answered_fork_still_delivers_its_answer() {
    let pool = test_pool().await;
    let server = MockServer::start().await;
    let asker = create_test_agent(&pool, "asker", None).await;
    let target = create_test_agent(&pool, "target", None).await;
    let fork = fork(&pool, &target.title, &target, None).await;
    let asker = db::MessageSender::Agent(asker.id);
    let question = "where are the tapes?";
    let callback = ask_callback(&pool, &asker, Some(&fork.id), 60, question).await;
    db::set_agent_spawn_callback_id(&pool, &fork.id, &callback.id)
        .await
        .unwrap();
    let message = create_test_message(&pool, &fork.id, question).await;
    persisted_answer(&pool, &fork.id, &[&message], "in the basement").await;

    let fork = agent_row(&pool, &fork.id).await;
    run_turn(&ollama_executor(&pool, &server), &fork).await;

    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no LLM request may be issued for an already-answered batch"
    );
    let resolved = callback_row(&pool, &callback.id).await;
    assert_eq!(
        resolved.status,
        db::CallbackStatus::Fulfilled,
        "the executor must settle the fork's ask"
    );
    assert_eq!(
        resolved.response_payload.as_deref(),
        Some("in the basement")
    );
    let reaped = agent_row(&pool, &fork.id).await;
    assert_eq!(reaped.status, db::AgentStatus::Terminated);
}
