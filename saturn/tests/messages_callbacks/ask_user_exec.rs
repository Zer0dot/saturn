//! Integration coverage for `ask_user`'s `exec()` glue: persisted callback
//! columns + `AgentAskUser` SSE event shape, for the scalar and batch paths.

use saturn::config::Config;
use saturn::credentials::CredentialKey;
use saturn::db;
use saturn::events::SystemEvent;
use saturn::mcp::{McpSpawnConfig, McpSupervisor};
use saturn::skills::sync_wait;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use saturn::watcher::WatcherRuntime;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::sync::broadcast;

use crate::common::test_pool;

/// Runs `ask_user` through the real dispatch router, draining emitted events.
async fn run_ask_user(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    args: &Value,
) -> (ToolResult, Vec<SystemEvent>) {
    let (tx, mut rx) = broadcast::channel(64);

    // ToolContext requires these even though ask_user ignores them.
    let config = Config::default();
    let resolved_tiers = config.resolve_tiers().expect("default tiers resolve");
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watcher_runtime = WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();

    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tx,
        sandbox: &sandbox,
        protected_paths: &protected_paths,
        uploads_dir: "data/uploads",
        injected_integrations: &injected_integrations,
        resolved_tiers: &resolved_tiers,
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: Default::default(),
        mcp_namespace_map: &mcp_namespace_map,
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &interrupt_map,
        sync_parked: &sync_parked,
        watcher_runtime: &watcher_runtime,
    };

    let result = execute_tool(&ctx, "ask_user", args).await;

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (result, events)
}

/// The lone `AgentAskUser` event emitted by a run, panicking if absent.
fn ask_user_event(events: &[SystemEvent]) -> &SystemEvent {
    events
        .iter()
        .find(|e| matches!(e, SystemEvent::AgentAskUser { .. }))
        .expect("ask_user must emit an AgentAskUser event")
}

#[tokio::test]
async fn exec_single_question_writes_scalar_callback_and_event() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let args = json!({
        "questions": [{ "question": "Pick a color", "options": ["red", "blue"] }]
    });
    let (result, events) = run_ask_user(&pool, &agent.id, &args).await;

    let callback_id = match result {
        ToolResult::Success(v) => v["callback_id"].as_str().unwrap().to_string(),
        other => panic!("expected Success, got {:?}", as_dbg(&other)),
    };

    // Persisted callback: single asks keep the scalar columns; sub_questions NULL.
    let cb = db::get_callback(&pool, &callback_id)
        .await
        .unwrap()
        .expect("callback persisted");
    assert_eq!(cb.question.as_deref(), Some("Pick a color"));
    assert_eq!(
        cb.options,
        Some(vec!["red".to_string(), "blue".to_string()])
    );
    assert!(
        cb.sub_questions.is_none(),
        "single ask must not populate sub_questions"
    );

    // SSE event mirrors the scalar shape: question/options carry it, sub empty.
    match ask_user_event(&events) {
        SystemEvent::AgentAskUser {
            callback_id: ev_cb,
            question,
            options,
            sub_questions,
            ..
        } => {
            assert_eq!(ev_cb, &callback_id);
            assert_eq!(question, "Pick a color");
            assert_eq!(options, &["red".to_string(), "blue".to_string()]);
            assert!(
                sub_questions.is_empty(),
                "single ask event must not carry sub_questions"
            );
        }
        other => panic!("expected AgentAskUser, got {other:?}"),
    }
}

#[tokio::test]
async fn exec_multi_question_writes_batch_callback_and_event() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let args = json!({
        "questions": [
            { "question": "Color?", "options": ["red", "blue"] },
            { "question": "Why?" }
        ]
    });
    let (result, events) = run_ask_user(&pool, &agent.id, &args).await;

    let callback_id = match result {
        ToolResult::Success(v) => {
            // Glue reports the batch as ONE callback covering both questions.
            assert_eq!(v["question_count"].as_u64(), Some(2));
            v["callback_id"].as_str().unwrap().to_string()
        }
        other => panic!("expected Success, got {:?}", as_dbg(&other)),
    };

    // Persisted callback: batch fills sub_questions, scalars stay NULL.
    let cb = db::get_callback(&pool, &callback_id)
        .await
        .unwrap()
        .expect("callback persisted");
    assert!(
        cb.question.is_none() && cb.options.is_none(),
        "batch must leave scalar question/options NULL"
    );
    let subs = cb.sub_questions.expect("batch populates sub_questions");
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].question, "Color?");
    assert_eq!(subs[0].options, vec!["red".to_string(), "blue".to_string()]);
    assert_eq!(subs[1].question, "Why?");
    assert!(subs[1].options.is_empty());

    // SSE event carries the batch in sub_questions; scalar fields are empty.
    match ask_user_event(&events) {
        SystemEvent::AgentAskUser {
            callback_id: ev_cb,
            question,
            options,
            sub_questions,
            ..
        } => {
            assert_eq!(ev_cb, &callback_id);
            assert!(
                question.is_empty() && options.is_empty(),
                "batch event must leave scalar question/options empty"
            );
            assert_eq!(sub_questions.len(), 2);
            assert_eq!(sub_questions[0].question, "Color?");
            assert_eq!(sub_questions[1].question, "Why?");
        }
        other => panic!("expected AgentAskUser, got {other:?}"),
    }
}

#[tokio::test]
async fn exec_rejects_empty_questions() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let (result, events) = run_ask_user(&pool, &agent.id, &json!({ "questions": [] })).await;
    assert!(
        matches!(result, ToolResult::Error(_)),
        "empty questions array must error"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SystemEvent::AgentAskUser { .. })),
        "a rejected ask must not emit AgentAskUser"
    );
}

/// `ToolResult` isn't `Debug`; render just the variant + payload for panics.
fn as_dbg(r: &ToolResult) -> String {
    match r {
        ToolResult::Success(v) => format!("Success({v})"),
        ToolResult::SuccessWithBinary(v, _) => format!("SuccessWithBinary({v})"),
        ToolResult::Error(e) => format!("Error({e})"),
    }
}

#[tokio::test]
async fn exec_tolerates_json_encoded_questions_string() {
    // Incident regression: the model double-encoded the array; the call must
    // succeed instead of looping on "Missing 'questions' array".
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let args = json!({
        "questions": "[{\"question\": \"Pick a color\", \"options\": [\"red\", \"blue\"]}]"
    });
    let (result, events) = run_ask_user(&pool, &agent.id, &args).await;

    let callback_id = match result {
        ToolResult::Success(v) => v["callback_id"].as_str().unwrap().to_string(),
        other => panic!("expected Success, got {:?}", as_dbg(&other)),
    };
    let cb = db::get_callback(&pool, &callback_id)
        .await
        .unwrap()
        .expect("callback persisted");
    assert_eq!(cb.question.as_deref(), Some("Pick a color"));
    ask_user_event(&events);
}

#[tokio::test]
async fn exec_tolerates_whole_args_as_json_string() {
    // genai's OpenAI-compat fallback can leave the ENTIRE args as one string;
    // the dispatch-level repair must recover it before routing.
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let args = json!("{\"questions\": [{\"question\": \"Pick a color\"}]}");
    let (result, _events) = run_ask_user(&pool, &agent.id, &args).await;
    match result {
        ToolResult::Success(v) => assert!(v["callback_id"].is_string()),
        other => panic!("expected Success, got {:?}", as_dbg(&other)),
    }
}

#[tokio::test]
async fn exec_unparseable_questions_string_gets_corrective_error() {
    let pool = test_pool().await;
    let agent = db::create_agent(&pool, "asker", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let args = json!({"questions": "definitely not json"});
    let (result, _events) = run_ask_user(&pool, &agent.id, &args).await;
    match result {
        ToolResult::Error(e) => {
            assert!(e.contains("arrived as a string"), "{e}");
            assert!(e.contains("Do not JSON-encode"), "{e}");
        }
        other => panic!("expected Error, got {:?}", as_dbg(&other)),
    }
}
