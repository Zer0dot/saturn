use super::compaction_support::{execute, execute_err, processed, set_executing, window};
use crate::common::{
    agent_row, anthropic_sse, create_test_agent, create_test_message, drain, exec, llm_requests,
    openai_chat_sse, openai_tool_call, scalar, test_app_with_config_and_state, test_config,
    test_pool, wait_for, wait_until, Api,
};
use axum::http::Method;
use genai::chat::{ChatMessage, ContentPart, MessageContent, ToolCall, ToolResponse};
use saturn::api::AppState;
use saturn::context::calibration::TokenRatio;
use saturn::context::CompactionError;
use saturn::db::{self, MessageSender};
use saturn::events::SystemEvent;
use saturn::executor::{ExecutorContext, ExecutorError};
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::{matchers::method, Mock, MockServer, Request, Respond, ResponseTemplate};

/// Fake provider for both wires: Anthropic at `/messages`, else OpenAI chat.
/// Streamed requests answer "Acknowledged." (OpenAI first serves any queued
/// tool `calls`); other requests are summaries.
#[derive(Clone, Default)]
struct Provider {
    calls: Arc<Mutex<VecDeque<(String, Value)>>>,
    summary: Arc<Mutex<Option<String>>>,
    stop_reason: Arc<Mutex<Option<String>>>,
    /// HTTP status every OpenAI summary request fails with.
    summary_status: Arc<Mutex<Option<u16>>>,
}

impl Provider {
    fn queue_call(&self, name: &str, args: Value) {
        self.calls.lock().unwrap().push_back((name.into(), args));
    }
}

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap();
        let anthropic = request.url.path().ends_with("/messages");
        if body["stream"] == true {
            let stream = if anthropic {
                anthropic_sse(&[json!({"type":"text","text":"Acknowledged."})], None)
            } else {
                match self.calls.lock().unwrap().pop_front() {
                    Some((name, args)) => {
                        let id = format!("call_{}", uuid::Uuid::new_v4().simple());
                        openai_chat_sse("", &[openai_tool_call(0, &id, &name, args)])
                    }
                    None => openai_chat_sse("Acknowledged.", &[]),
                }
            };
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(stream);
        }
        let summary = self.summary.lock().unwrap().clone();
        let summary = summary.unwrap_or_else(|| "Summary retained.".into());
        let stop = self.stop_reason.lock().unwrap().clone();
        if anthropic {
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"summary", "type":"message", "role":"assistant", "model":model,
                "content":[{"type":"text", "text":summary}],
                "stop_reason":stop.unwrap_or_else(|| "end_turn".into()), "stop_sequence":null,
                "usage":{"input_tokens":1,"output_tokens":2}
            }));
        }
        if let Some(status) = *self.summary_status.lock().unwrap() {
            return ResponseTemplate::new(status).set_body_json(json!({"error":{"message":"synthetic provider auth failure","type":"authentication_error"}}));
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "id":"summary", "object":"chat.completion", "model":model,
            "choices":[{"index":0,"message":{"role":"assistant","content":summary},"finish_reason":stop.unwrap_or_else(|| "stop".into())}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        }))
    }
}

/// Executor for `model` against a mock serving `responder`, with `uploads/`
/// and the owner workspace `owner/` in the returned directory.
async fn fixture_with(
    model: &str,
    responder: impl Respond + 'static,
) -> (tempfile::TempDir, MockServer, ExecutorContext, db::Agent) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("uploads")).unwrap();
    std::fs::create_dir(directory.path().join("owner")).unwrap();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Owner", None).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(responder)
        .mount(&server)
        .await;
    let mut context =
        super::redispatch_skip::executor_for(pool, format!("{}/", server.uri()), model);
    context.uploads_dir = directory.path().join("uploads").to_str().unwrap().into();
    context.workspace_dir = Some(directory.path().join("owner"));
    context.skills_config.enabled = false;
    context.tools_config.bash.user = None;
    (directory, server, context, agent)
}

async fn fixture() -> (
    tempfile::TempDir,
    MockServer,
    Provider,
    ExecutorContext,
    db::Agent,
) {
    let provider = Provider::default();
    let (directory, server, context, agent) =
        fixture_with("openai::gpt-4o", provider.clone()).await;
    set_key(&context, ProviderName::OpenAI);
    (directory, server, provider, context, agent)
}

fn set_key(context: &ExecutorContext, provider: ProviderName) {
    let mut keys = context.provider_keys.write().unwrap();
    keys.set(provider, "hermetic-key".into());
}

async fn attach(
    pool: &SqlitePool,
    to: &str,
    sender: MessageSender,
    paths: &[&Path],
    payload: &str,
) -> db::Message {
    let attachments: Vec<String> = paths.iter().map(|p| p.to_str().unwrap().into()).collect();
    let message = db::NewMessage {
        attachments: Some(&attachments),
        ..db::NewMessage::new(&sender, to, payload)
    };
    db::create_message(pool, message).await.unwrap()
}

async fn append(pool: &SqlitePool, agent_id: &str, message: &ChatMessage, label: &str) {
    db::append_history_message(pool, agent_id, message, None, Some(label))
        .await
        .unwrap();
}

async fn bodies(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|request| String::from_utf8(request.body).unwrap())
        .collect()
}

/// Requests that asked for a streamed answer (as opposed to summaries).
fn streamed(requests: &[Value]) -> Vec<&Value> {
    requests
        .iter()
        .filter(|body| body["stream"] == true)
        .collect()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// Contents of every file directly in `dir`.
fn file_texts(dir: &Path) -> Vec<String> {
    let paths = entries(dir);
    paths
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

async fn set_system_prompt(pool: &SqlitePool, agent_id: &str, prompt: &str) {
    let sql = "UPDATE agents SET system_prompt=? WHERE id=?";
    exec(pool, sql, &[prompt, agent_id]).await;
}

async fn set_model(pool: &SqlitePool, agent_id: &str, model: &str) {
    exec(
        pool,
        "UPDATE agents SET model=? WHERE id=?",
        &[model, agent_id],
    )
    .await;
}

async fn history_rows(pool: &SqlitePool, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT message_json FROM agent_history WHERE agent_id=? ORDER BY seq")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Rows of `agent_id` that carry `message_id` provenance.
async fn linked(pool: &SqlitePool, agent_id: &str, message_id: &str) -> i64 {
    let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id=? AND message_id=?";
    scalar(pool, sql, &[agent_id, message_id]).await
}

/// Ephemeral fork of `source` (also its parent) at its latest history row.
async fn snapshot_fork(pool: &SqlitePool, source: &db::Agent) -> db::Agent {
    let snapshot = db::get_latest_history_rowid(pool, &source.id)
        .await
        .unwrap();
    db::create_ephemeral_agent(
        pool,
        "Fork",
        None,
        Some(&source.id),
        None,
        None,
        None,
        None,
        &source.id,
        snapshot,
    )
    .await
    .unwrap()
}

/// A persistent copy of `source`, then a promoted fork of it.
async fn copy_and_promote(pool: &SqlitePool, source: &db::Agent) -> [db::Agent; 2] {
    let copy = db::duplicate_persistent_agent(pool, &Default::default(), source, "Copy", None)
        .await
        .unwrap();
    let fork = snapshot_fork(pool, source).await;
    let promoted = db::materialize_persistent_fork(pool, &Default::default(), &fork, "Promoted")
        .await
        .unwrap();
    [copy, promoted]
}

#[tokio::test]
async fn both_scouts_reuse_the_parent_request_through_its_history_breakpoint() {
    use genai::resolver::{AuthData, ServiceTargetResolver};
    use saturn::skills::scout::{spawn_scout_fork, Review};

    for model in ["anthropic::claude-opus-4-8", "openai::gpt-5.6"] {
        let (_dir, server, _, mut ctx, parent) = fixture().await;
        ctx.model = Arc::new(model.into());
        ctx.skills_config.enabled = true;
        ctx.workspace_config.enabled = false;
        set_key(&ctx, ProviderName::Anthropic);
        // Preserve the official OpenAI dialect but send only to the local fake.
        let openai = model.starts_with("openai::");
        if openai {
            let url = format!("{}/chat/completions", server.uri());
            ctx.client = genai::Client::builder()
                .with_service_target_resolver(ServiceTargetResolver::from_resolver_fn(
                    move |mut target: genai::ServiceTarget| {
                        target.auth = AuthData::RequestOverride {
                            url: url.clone(),
                            headers: genai::Headers::from(("content-type", "application/json")),
                        };
                        Ok(target)
                    },
                ))
                .build()
                .unwrap();
        }
        create_test_message(&ctx.pool, &parent.id, "Review the task").await;
        execute(&ctx, &parent).await;
        for review in [Review::Skill, Review::Tool { pins: vec![] }] {
            let id = spawn_scout_fork(
                review,
                &ctx.pool,
                &ctx.events,
                &ctx.interrupt_map,
                &ctx.workspace_config,
                &parent,
                60,
            )
            .await
            .unwrap();
            let fork = agent_row(&ctx.pool, &id).await;
            assert_ne!(fork.title, parent.title);
            execute(&ctx, &fork).await;
        }
        let requests = llm_requests(&server).await;
        assert_eq!(requests.len(), 3);
        let chat = &requests[0];
        let prefix = chat["messages"].as_array().unwrap();
        let boundary = &prefix.last().unwrap()["content"][0];
        if openai {
            assert_eq!(chat["prompt_cache_key"], parent.id);
            assert_eq!(boundary["prompt_cache_breakpoint"]["mode"], "explicit");
        } else {
            assert_eq!(chat["system"][0]["cache_control"]["type"], "ephemeral");
            assert_eq!(boundary["cache_control"]["type"], "ephemeral");
        }
        for scout in &requests[1..] {
            for field in ["tools", "system", "prompt_cache_key"] {
                assert_eq!(chat[field], scout[field], "{model}: {field}");
            }
            let messages = scout["messages"].as_array().unwrap();
            assert!(messages.starts_with(prefix), "{model}");
            assert_eq!(messages[prefix.len()]["role"], "assistant", "{model}");
            assert_eq!(messages[prefix.len() + 1]["role"], "user", "{model}");
        }
    }
}

#[tokio::test]
async fn activity_dispatches_two_independent_reviews_that_answer_and_terminate() {
    use saturn::skills::scout::{set_interval, ScoutKind};
    let (_dir, _server, provider, mut ctx, parent) = fixture().await;
    ctx.skills_config.enabled = true;
    for kind in [ScoutKind::Skill, ScoutKind::Tool] {
        set_interval(&ctx.pool, kind, 1).await.unwrap();
    }
    create_test_message(&ctx.pool, &parent.id, "Work on the current task").await;
    provider.queue_call("search_agents", json!({"query":"synthetic"}));
    execute(&ctx, &parent).await;
    let reviews = db::list_ready_agents(&ctx.pool).await.unwrap();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews.iter().filter(|r| r.agent.is_skill_scout).count(), 1);
    assert_ne!(
        reviews[0].agent.spawn_callback_id,
        reviews[1].agent.spawn_callback_id
    );
    let before = history_rows(&ctx.pool, &parent.id).await;
    for r in reviews {
        let fork = r.agent;
        assert_eq!(
            fork.ephemeral_parent_id.as_deref(),
            Some(parent.id.as_str())
        );
        let tool_parent = db::live_tool_scout_parent(&ctx.pool, &fork.id).await;
        assert_eq!(tool_parent.unwrap().is_some(), !fork.is_skill_scout);
        execute(&ctx, &fork).await;
        assert_eq!(
            agent_row(&ctx.pool, &fork.id).await.status,
            db::AgentStatus::Terminated
        );
        let tool_parent = db::live_tool_scout_parent(&ctx.pool, &fork.id).await;
        assert!(tool_parent.unwrap().is_none());
    }
    // Neither fork's prose nor a third review becomes a parent delivery.
    assert_eq!(history_rows(&ctx.pool, &parent.id).await, before);
    assert!(db::list_ready_agent_candidates(&ctx.pool)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn actual_requests_reference_initial_queued_agent_and_replayed_text_attachments() {
    let (directory, server, provider, mut context, agent) = fixture().await;
    let pool = context.pool.clone();
    let sender = create_test_agent(&pool, "Sender", None).await;
    let user = MessageSender::User("user1".into());
    let mut originals = Vec::new();
    for extension in ["txt", "log", "py", "html", "json", "rs", "unknown"] {
        let path = directory
            .path()
            .join("uploads")
            .join(format!("small.{extension}"));
        let contents = format!("PRIVATE_AUTOMATIC_BODY_{extension}_9e07");
        std::fs::write(&path, &contents).unwrap();
        attach(
            &pool,
            &agent.id,
            user.clone(),
            &[&path],
            "initial [attachment:1]",
        )
        .await;
        execute(&context, &agent).await;
        let requests = bodies(&server).await;
        let request = requests.last().unwrap();
        assert!(request.contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(request.contains(&hex::encode(Sha256::digest(contents.as_bytes()))));
        assert!(!request.contains(&contents));
        originals.push((path, contents));
    }
    let from_sender = MessageSender::Agent(sender.id.clone());
    for (path, _) in &originals[..3] {
        attach(
            &pool,
            &agent.id,
            from_sender.clone(),
            &[path],
            "queued [attachment:1]",
        )
        .await;
    }
    for _ in 0..3 {
        execute(&context, &agent).await;
    }
    context.model = Arc::new("openai::gpt-4.1".into());
    create_test_message(&pool, &agent.id, "after model switch").await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    let last = requests.last().unwrap();
    assert!(last.contains("gpt-4.1"));
    assert!(requests
        .iter()
        .any(|body| body.contains("From: Sender (agent:")));
    for (path, original) in &originals {
        assert!(last.contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(requests.iter().all(|request| !request.contains(original)));
        assert_eq!(std::fs::read_to_string(path).unwrap(), *original);
    }
    provider.queue_call("read_upload", json!({"filename":"small.txt"}));
    create_test_message(&pool, &agent.id, "explicit read").await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    assert!(requests.last().unwrap().contains(&originals[0].1));
    assert!(requests.last().unwrap().contains("tool_call_id"));
}

#[tokio::test]
async fn actual_requests_bound_original_html_and_tools_in_the_owner_workspace() {
    let (directory, server, provider, context, agent) = fixture().await;
    let (owner, uploads) = (
        directory.path().join("owner"),
        directory.path().join("uploads"),
    );
    let original = format!(
        "<html><img src=\"data:image/png;base64,{}\"></html>",
        "A".repeat(31_079_993)
    );
    create_test_message(&context.pool, &agent.id, &original).await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    let request = requests.last().unwrap();
    assert!(request.len() < 1024 * 1024);
    assert!(request.contains("Bounded context excerpt"));
    assert!(request.contains(&hex::encode(Sha256::digest(original.as_bytes()))));
    let archived = entries(&owner);
    assert_eq!(archived.len(), 1);
    assert_eq!(std::fs::read_to_string(&archived[0]).unwrap(), original);
    assert!(entries(&uploads).is_empty());
    assert!(request.contains(archived[0].to_str().unwrap()));
    assert!(!request.contains("[File: context-"));

    let tool_path = owner.join("large.txt");
    let tool_original = format!("PRIVATE_TOOL_ORIGINAL\n{}", "B".repeat(300_000));
    std::fs::write(&tool_path, &tool_original).unwrap();
    provider.queue_call("read_file", json!({"path":tool_path,"offset":1,"limit":2}));
    create_test_message(&context.pool, &agent.id, "explicit large tool read").await;
    execute(&context, &agent).await;
    let last = bodies(&server).await.pop().unwrap();
    assert!(last.len() < 1024 * 1024);
    let archives = entries(&owner);
    let preserved_tool = archives
        .iter()
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("context-")
        })
        .any(|path| {
            let contents = std::fs::read_to_string(path).unwrap();
            contents.contains("PRIVATE_TOOL_ORIGINAL") && contents.contains(&"B".repeat(300_000))
        });
    assert!(preserved_tool, "artifacts={archives:?}, request={last}");
    assert!(entries(&uploads).is_empty());

    provider.queue_call("read_file", json!({"path":tool_path,"offset":1,"limit":1}));
    create_test_message(&context.pool, &agent.id, "bounded read of original").await;
    execute(&context, &agent).await;
    let request = bodies(&server).await.pop().unwrap();
    assert!(request.contains("PRIVATE_TOOL_ORIGINAL"));
}

#[tokio::test]
async fn legacy_text_replay_and_compaction_requests_remain_bounded() {
    use base64::Engine;
    let (directory, server, _, mut context, agent) = fixture().await;
    let pool = context.pool.clone();
    context.context_config.compact_tail_tokens = 0;
    let file = directory.path().join("uploads/tiny.py");
    std::fs::write(&file, "PRIVATE_LEGACY_BODY").unwrap();
    let old_html = directory.path().join("uploads/old.html");
    std::fs::write(&old_html, "<html>PRIVATE_LEGACY_HTML_BODY</html>").unwrap();
    let user = MessageSender::User("user1".into());
    let queued = attach(
        &pool,
        &agent.id,
        user,
        &[&file, &old_html],
        "legacy attachment",
    )
    .await;
    let html =
        base64::engine::general_purpose::STANDARD.encode("<html>PRIVATE_LEGACY_HTML_BODY</html>");
    let legacy = MessageContent::from_parts(vec![
        ContentPart::Text("before".into()),
        ContentPart::Text("\n--- File: tiny.py ---\nPRIVATE_LEGACY_BODY\n--- End file ---".into()),
        ContentPart::from_binary_base64("text/html", html, Some("old.html".into())),
        ContentPart::Text("after".into()),
    ]);
    db::append_history_message(
        &pool,
        &agent.id,
        &ChatMessage::user(legacy),
        Some(&queued.id),
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    db::mark_messages_processed(&pool, &[queued.id])
        .await
        .unwrap();
    append(&pool, &agent.id, &ChatMessage::assistant("ok"), "self").await;
    create_test_message(&pool, &agent.id, "replay").await;
    execute(&context, &agent).await;
    assert!(bodies(&server)
        .await
        .iter()
        .all(|request| !request.contains("PRIVATE_LEGACY_BODY")
            && !request.contains("PRIVATE_LEGACY_HTML_BODY")
            && !request.contains("PGh0bWw+UFJJVkFURV9MRUdBQ1lfSFRNTF9CT0RZPC9odG1sPg==")));
    let original = format!("<html>{}</html>", "A".repeat(31_080_026));
    append(
        &pool,
        &agent.id,
        &ChatMessage::user(&original),
        "user:u:Tester",
    )
    .await;
    for _ in 0..300 {
        let row = ChatMessage::user("context to retain ".repeat(20));
        append(&pool, &agent.id, &row, "user:u:Tester").await;
    }
    context.compact(&agent.id, 200_000, None).await.unwrap();
    let requests = bodies(&server).await;
    assert!(requests.iter().all(|body| body.len() < 1024 * 1024));
    assert!(requests.last().unwrap().contains("Bounded context excerpt"));
    let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert!(serde_json::to_string(&history)
        .unwrap()
        .contains("Full original:"));
    assert!(file_texts(&directory.path().join("owner")).contains(&original));
}

#[tokio::test]
async fn inherited_private_pointer_does_not_grant_or_republish_file_access() {
    let (directory, server, provider, mut context, parent) = fixture().await;
    let original = "PARENT_PRIVATE_ORIGINAL";
    let parent_file = directory.path().join("owner/private.txt");
    std::fs::write(&parent_file, original).unwrap();
    let pointer = format!(
        "Private original at {}; current file authorization required",
        parent_file.display()
    );
    append(
        &context.pool,
        &parent.id,
        &ChatMessage::user(pointer),
        "user:u:Tester",
    )
    .await;
    let fork = snapshot_fork(&context.pool, &parent).await;
    std::fs::create_dir(directory.path().join("fork")).unwrap();
    context.workspace_dir = Some(directory.path().join("fork"));
    context.protected_paths = Arc::new(saturn::tools::protected::ProtectedPaths::from_config(&[
        directory.path().join("owner").to_str().unwrap().into(),
    ]));
    provider.queue_call("read_file", json!({"path":parent_file}));
    create_test_message(&context.pool, &fork.id, "attempt explicit inherited read").await;
    execute(&context, &fork).await;
    let requests = bodies(&server).await;
    assert!(requests.iter().all(|body| !body.contains(original)));
    let last = requests.last().unwrap();
    assert!(last.contains("Path is protected"), "{last}");
    assert!(entries(&directory.path().join("uploads")).is_empty());
    assert!(entries(&directory.path().join("fork")).is_empty());
}

#[tokio::test]
async fn aggregate_text_bound_preserves_originals_before_provider_serialization() {
    let (directory, server, _, context, agent) = fixture().await;
    let user = MessageSender::User("user1".into());
    let text = "A".repeat(40_000);
    for _ in 0..30 {
        let message = db::NewMessage::new(&user, &agent.id, &text);
        db::create_message(&context.pool, message).await.unwrap();
    }
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|request| request.len() < 1024 * 1024));
    assert!(requests.last().unwrap().contains("Bounded context excerpt"));
    assert!(file_texts(&directory.path().join("owner"))
        .iter()
        .any(|archived| archived.contains(&text)));
}

#[tokio::test]
async fn switching_to_smaller_context_rejects_irreducible_instructions_without_dispatch() {
    let (_, server, _, mut context, agent) = fixture().await;
    create_test_message(&context.pool, &agent.id, "normal context").await;
    execute(&context, &agent).await;
    let initial_requests = bodies(&server).await.len();
    context.model = Arc::new("openai::gpt-4.1".into());
    context.context_config.max_tokens = 1000;
    context.context_config.compact_threshold = 900;
    create_test_message(&context.pool, &agent.id, "small context").await;
    let error = execute_err(&context, &agent).await;
    assert!(
        error.to_string().contains("standing instructions"),
        "{error}"
    );
    assert_eq!(bodies(&server).await.len(), initial_requests);
}

#[tokio::test]
async fn oversized_generated_compaction_summary_is_preserved_before_tokenization() {
    let (directory, server, provider, mut context, agent) = fixture().await;
    context.context_config.compact_tail_tokens = 0;
    let original = format!("{}END", "GENERATED_SUMMARY_ORIGINAL ".repeat(120_000));
    *provider.summary.lock().unwrap() = Some(original.clone());
    let earlier = ChatMessage::user("earlier history".repeat(100));
    append(&context.pool, &agent.id, &earlier, "user:u:Tester").await;
    let history = context.compact(&agent.id, 200_000, None).await.unwrap();
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(serialized.len() < 64 * 1024);
    assert!(serialized.contains("Bounded context excerpt"));
    assert!(
        serialized.contains(&hex::encode(Sha256::digest(original.as_bytes()))),
        "{}",
        serialized.chars().take(1200).collect::<String>()
    );
    assert!(file_texts(&directory.path().join("owner")).contains(&original));
    assert_eq!(bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn copied_and_promoted_legacy_attachments_keep_provenance_after_source_compaction() {
    let (directory, server, _, mut context, source) = fixture().await;
    let pool = context.pool.clone();
    context.context_config.compact_tail_tokens = 0;
    let file = directory.path().join("uploads/legacy.py");
    let original = "PRIVATE_COPIED_LEGACY_17a8";
    std::fs::write(&file, original).unwrap();
    let user = MessageSender::User("u".into());
    let queued = attach(&pool, &source.id, user, &[&file], "legacy").await;
    let legacy = ChatMessage::user(MessageContent::from_parts(vec![
        ContentPart::Text("legacy".into()),
        ContentPart::Text(format!(
            "\n--- File: legacy.py ---\n{original}\n--- End file ---"
        )),
    ]));
    db::append_history_message(
        &pool,
        &source.id,
        &legacy,
        Some(&queued.id),
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    db::mark_messages_processed(&pool, std::slice::from_ref(&queued.id))
        .await
        .unwrap();
    append(
        &pool,
        &source.id,
        &ChatMessage::assistant("settled"),
        "self",
    )
    .await;
    let children = copy_and_promote(&pool, &source).await;
    // The causal regression: source history rows carrying provenance disappear.
    context.compact(&source.id, 200_000, None).await.unwrap();
    assert_eq!(linked(&pool, &source.id, &queued.id).await, 0);
    for child in &children {
        assert_eq!(linked(&pool, &child.id, &queued.id).await, 1);
        create_test_message(&pool, &child.id, "replay copied history").await;
        execute(&context, child).await;
    }
    assert!(bodies(&server)
        .await
        .iter()
        .all(|body| !body.contains(original)));
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
}

#[tokio::test]
async fn short_compaction_summary_retains_exact_tool_overflow_receipt() {
    let (directory, server, _, mut context, agent) = fixture().await;
    context.context_config.compact_tail_tokens = 0;
    let original = format!("PRIVATE_OVERFLOW_BODY {}", "tool original ".repeat(20_000));
    let call = ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
        call_id: "receipt_call".into(),
        fn_name: "bash".into(),
        fn_arguments: json!({"command":"true"}),
        thought_signatures: None,
    }]));
    let result = ChatMessage::from(ToolResponse::new("receipt_call", &original));
    for row in [call, result] {
        append(&context.pool, &agent.id, &row, "self").await;
    }
    let history = context.compact(&agent.id, 200_000, None).await.unwrap();
    let summary = serde_json::to_string(&history).unwrap();
    assert!(summary.contains("Compaction source archive"));
    let archives = entries(&directory.path().join("owner"));
    let source = archives
        .iter()
        .find(|path| {
            let text = std::fs::read_to_string(path).unwrap();
            text.contains("Bounded context excerpt") && text.contains("receipt_call")
        })
        .unwrap();
    assert!(summary.contains(source.to_str().unwrap()));
    let source_text = std::fs::read_to_string(source).unwrap();
    let original_file = archives
        .iter()
        .find(|path| std::fs::read_to_string(path).unwrap() == original)
        .unwrap();
    assert!(source_text.contains(original_file.to_str().unwrap()));
    assert!(source_text.contains(&hex::encode(Sha256::digest(original.as_bytes()))));
    let requests = bodies(&server).await;
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].contains("PRIVATE_OVERFLOW_BODY"));
    assert!(summary.len() < 64 * 1024);
}

#[tokio::test]
async fn copied_provenance_is_not_an_inflight_delivery_to_the_copy() {
    let pool = test_pool().await;
    let source = create_test_agent(&pool, "Pending source", None).await;
    let queued = create_test_message(&pool, &source.id, "pending source delivery").await;
    db::append_history_message(
        &pool,
        &source.id,
        &ChatMessage::user(&queued.payload),
        Some(&queued.id),
        Some("user"),
    )
    .await
    .unwrap();
    let rowid = db::get_latest_history_rowid(&pool, &source.id)
        .await
        .unwrap()
        .unwrap();
    append(
        &pool,
        &source.id,
        &ChatMessage::assistant("settled copied body"),
        "self",
    )
    .await;
    let pre_inflight = db::get_pre_inflight_snapshot_rowid(&pool, &source.id).await;
    assert_eq!(pre_inflight.unwrap(), Some(rowid - 1));
    for child in copy_and_promote(&pool, &source).await {
        let latest = db::get_latest_history_rowid(&pool, &child.id).await;
        let pre_inflight = db::get_pre_inflight_snapshot_rowid(&pool, &child.id).await;
        assert_eq!(pre_inflight.unwrap(), latest.unwrap());
        assert_eq!(
            linked(&pool, &child.id, &queued.id).await,
            1,
            "provenance survives independently of delivery ownership"
        );
        let own = create_test_message(&pool, &child.id, "actual copy delivery").await;
        db::append_history_message(
            &pool,
            &child.id,
            &ChatMessage::user(&own.payload),
            Some(&own.id),
            Some("user"),
        )
        .await
        .unwrap();
        let latest = db::get_latest_history_rowid(&pool, &child.id).await;
        let pre_inflight = db::get_pre_inflight_snapshot_rowid(&pool, &child.id).await;
        assert_eq!(pre_inflight.unwrap(), Some(latest.unwrap().unwrap() - 1));
    }
}

struct DispatchTask(tokio::task::JoinHandle<()>);
impl Drop for DispatchTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn start_dispatcher(state: &AppState, client: genai::Client) -> DispatchTask {
    let sandbox = Arc::new(
        saturn::tools::sandbox::SandboxPolicy::from_config(&state.config.tools.sandbox).unwrap(),
    );
    DispatchTask(tokio::spawn(saturn::dispatcher::run_dispatcher(
        saturn::dispatcher::DispatcherDeps {
            pool: state.pool.clone(),
            config: state.config.clone(),
            events: state.events.clone(),
            sandbox,
            protected_paths: Arc::new(saturn::tools::protected::ProtectedPaths::from_config(&[])),
            client,
            interrupt_map: state.interrupt_map.clone(),
            resolved_tiers: state.tiers.clone(),
            credential_key: state.credential_key.clone(),
            mcp: state.mcp.clone(),
            demos: state.demos.clone(),
            watcher: state.watcher.clone(),
            dispatcher_control: state.dispatcher_control.clone(),
            dispatcher_cap: state.dispatcher_cap.clone(),
            provider_keys: state.provider_keys.clone(),
            models_overrides: state.models_overrides.clone(),
            model_context: state.model_context.clone(),
            discovered_models: state.discovered_models.clone(),
            user_store: state.user_store.clone(),
        },
    )))
}

/// A dispatch-capable app whose `limit`-token window sends every request to
/// the [`fixture`] provider; returns its `gpt-4o` agent.
async fn dispatch_fixture(
    limit: usize,
) -> (
    tempfile::TempDir,
    MockServer,
    axum::Router,
    AppState,
    genai::Client,
    db::Agent,
) {
    let (directory, server, _, context, _) = fixture().await;
    let mut config = test_config();
    config.context = window(limit, limit * 2 / 5, limit / 10);
    config.dispatcher.poll_interval_ms = 20;
    config.skills.enabled = false;
    config.tools.bash.user = None;
    config.uploads.dir = context.uploads_dir.clone();
    config.workspace.enabled = true;
    config.workspace.root = directory
        .path()
        .join("workspaces")
        .to_string_lossy()
        .into_owned();
    let (app, state) = test_app_with_config_and_state(config).await;
    *state.tiers.write().unwrap() = (*context.resolved_tiers).clone();
    for provider in [ProviderName::OpenAI, ProviderName::Anthropic] {
        let mut keys = state.provider_keys.write().unwrap();
        keys.set(provider, "hermetic-key".into());
    }
    let mut agent = create_test_agent(&state.pool, "Dispatch owner", None).await;
    set_model(&state.pool, &agent.id, "openai::gpt-4o").await;
    agent.model = Some("openai::gpt-4o".into());
    (directory, server, app, state, context.client, agent)
}

const DISPATCH_DEADLINE: Duration = Duration::from_secs(30);

async fn wait_for_status(pool: &SqlitePool, id: &str, status: db::AgentStatus) -> db::Agent {
    let what = format!("dispatcher reaches {status:?} without redispatching forever");
    wait_for(&what, DISPATCH_DEADLINE, || async {
        let agent = agent_row(pool, id).await;
        (agent.status == status).then_some(agent)
    })
    .await
}

async fn wait_for_delivery(pool: &SqlitePool, id: &str) {
    let what = "queued delivery finishes without an autonomous retry loop";
    wait_until(what, DISPATCH_DEADLINE, || processed(pool, id)).await;
}

#[tokio::test]
async fn dispatcher_preserves_supported_standing_instructions_above_64k() {
    let (_directory, server, _, state, client, agent) = dispatch_fixture(1_000_000).await;
    let policy = format!(
        "AUTHORED_POLICY_START\n{}\nAUTHORED_POLICY_END",
        "Keep authorized originals private; verify requested changes with targeted tests.\n"
            .repeat(1_100)
    );
    assert!(policy.len() > 80_000);
    set_system_prompt(&state.pool, &agent.id, &policy).await;
    let queued = create_test_message(
        &state.pool,
        &agent.id,
        "apply the normal standing instructions",
    )
    .await;
    let _dispatcher = start_dispatcher(&state, client);
    // Supported instructions must reach the provider and acknowledge the message.
    wait_for_delivery(&state.pool, &queued.id).await;
    let requests = llm_requests(&server).await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains(&policy));
    wait_for_status(&state.pool, &agent.id, db::AgentStatus::Idle).await;
}

#[tokio::test]
async fn dispatcher_halts_irreducible_context_once_and_retains_delivery() {
    let (_directory, server, app, state, client, agent) = dispatch_fixture(1_024).await;
    let api = Api::login(&app, "Tester").await;
    let queued = create_test_message(&state.pool, &agent.id, "retain this delivery").await;
    let mut events = state.events.subscribe();
    let _dispatcher = start_dispatcher(&state, client);
    let halted = wait_for_status(&state.pool, &agent.id, db::AgentStatus::Errored).await;
    assert!(halted
        .error_message
        .as_deref()
        .unwrap()
        .contains("Context ingress"));
    // Deterministic failures must not busy-retry: it stays halted.
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(
        agent_row(&state.pool, &agent.id).await.status,
        db::AgentStatus::Errored
    );
    assert!(!processed(&state.pool, &queued.id).await);
    assert!(db::list_ready_agents(&state.pool).await.unwrap().is_empty());
    assert!(bodies(&server).await.is_empty());
    let executions = drain(&mut events)
        .into_iter()
        .filter(|event| {
            matches!(event, SystemEvent::AgentStatusChanged {id, status}
                if *id == agent.id && status == "executing")
        })
        .count();
    assert_eq!(executions, 1, "deterministic failures must not busy-retry");
    // Explicit settings repair + existing retry endpoint recovers the same
    // queued message, without truncating its already-appended history.
    state.model_context.write().unwrap().insert(
        "openai::gpt-4o".into(),
        saturn::config::ModelContextOverride {
            max_tokens: Some(200_000),
            compact_threshold: Some(80_000),
            ..Default::default()
        },
    );
    let retry = format!("/api/v1/agents/{}/retry", agent.id);
    api.call(Method::POST, &retry, None).await.ok();
    wait_for_delivery(&state.pool, &queued.id).await;
    assert_eq!(bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn dispatcher_preserves_full_custom_policy_across_opus_and_sol_model_switch() {
    let (_directory, server, _, state, client, agent) = dispatch_fixture(1_000_000).await;
    let global = format!(
        "GLOBAL_START\n{}GLOBAL_END",
        "Global authorized standing policy.\n".repeat(20_000)
    );
    let agent_policy = format!(
        "AGENT_START\n{}AGENT_END",
        "Agent authored long custom policy.\n".repeat(20_000)
    );
    assert!(global.len() + agent_policy.len() > 1_260_000);
    db::set_setting(&state.pool, "system_prompt_addendum", &global)
        .await
        .unwrap();
    set_system_prompt(&state.pool, &agent.id, &agent_policy).await;
    // The fake provider reports no usable usage, so seed the Opus reading a
    // real first response would leave (cl100k-sized here). Uncalibrated, the
    // 2.0 default would put this ~220k standing policy over the 400k trigger.
    TokenRatio::default()
        .record(
            &state.pool,
            Some(&agent.id),
            "anthropic::claude-opus-5-5",
            1_000,
            1_000,
        )
        .await;
    let mut events = state.events.subscribe();
    let _dispatcher = start_dispatcher(&state, client);
    // Reported names are routed through their real protocol adapters into the
    // fake provider; this makes no claim about those models' live availability.
    for model in ["anthropic::claude-opus-5-5", "openai::gpt-6.1-sol"] {
        set_model(&state.pool, &agent.id, model).await;
        let message =
            create_test_message(&state.pool, &agent.id, "apply all full standing policy").await;
        wait_for_delivery(&state.pool, &message.id).await;
        wait_for_status(&state.pool, &agent.id, db::AgentStatus::Idle).await;
    }
    let requests = llm_requests(&server).await;
    assert_eq!(
        requests.len(),
        2,
        "normal policy must not require compaction or retry"
    );
    // Calibrated, the standing policy fits the 400k trigger: no compaction.
    for event in drain(&mut events) {
        assert!(
            !matches!(event, SystemEvent::CompactionStarted { .. }),
            "unshrinkable standing context must not compact"
        );
    }
    for body in requests {
        let joined = |parts: &Value| -> String {
            let parts = parts.as_array().unwrap();
            parts
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect()
        };
        let (system, first) = (&body["system"], &body["messages"][0]["content"]);
        let policy = match (system.as_str(), first.as_str()) {
            (Some(text), _) => text.to_owned(),
            _ if system.is_array() => joined(system),
            (None, Some(text)) => text.to_owned(),
            (None, None) => joined(first),
        };
        assert!(policy.contains(&global));
        assert!(policy.contains(&agent_policy));
        assert!(!policy.contains("Bounded custom instructions"));
    }
}

#[tokio::test]
async fn oversized_custom_policy_is_excerpted_without_sharing_or_losing_settings() {
    for (workspace, max_tool_rounds) in [(true, 1), (false, 2)] {
        let (directory, server, _, mut context, mut agent) = fixture().await;
        let pool = context.pool.clone();
        context.tools_config.max_tool_rounds = max_tool_rounds;
        context.context_config = window(100_000, 40_000, 0);
        if !workspace {
            context.workspace_dir = None;
        }
        let original = format!(
            "CUSTOM_START\n{}\nCUSTOM_END",
            "Full operator-custom instructions retained here.\n".repeat(50000)
        );
        set_system_prompt(&pool, &agent.id, &original).await;
        agent.system_prompt = Some(original.clone());
        let queued = create_test_message(&pool, &agent.id, "complete this retained delivery").await;
        execute(&context, &agent).await;
        let requests = llm_requests(&server).await;
        assert_eq!(
            requests.len() - streamed(&requests).len(),
            0,
            "no compaction makes room for a policy that is over the window alone"
        );
        let request = streamed(&requests)[0];
        let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
        assert!(
            format!("{history:?}").contains("Acknowledged."),
            "internal recovery must not consume the actual provider/tool-round allowance and acknowledge unanswered work"
        );
        let policy = request["messages"][0]["content"].as_str().unwrap();
        assert!(policy.contains("CUSTOM_START"));
        assert!(!policy.contains("CUSTOM_END"));
        assert!(bodies(&server)
            .await
            .iter()
            .all(|body| body.len() < 1024 * 1024));
        assert!(saturn::context::count_tokens(&request.to_string()) < 100_000);
        assert_eq!(
            agent_row(&pool, &agent.id).await.system_prompt.as_deref(),
            Some(original.as_str())
        );
        assert!(processed(&pool, &queued.id).await);
        if workspace {
            assert!(policy.contains(&hex::encode(Sha256::digest(original.as_bytes()))));
            assert!(file_texts(&directory.path().join("owner")).contains(&original));
        } else {
            assert!(policy.contains("full original retained in agent settings; not a file pointer"));
            assert!(
                !file_texts(&directory.path().join("uploads")).contains(&original),
                "private custom instructions must not be shared via uploads"
            );
        }
    }
}

#[tokio::test]
async fn smaller_model_budget_recovers_custom_policy_after_history_compaction() {
    let (_directory, server, _, mut context, mut agent) = fixture().await;
    let pool = context.pool.clone();
    let policy = format!(
        "SMALLER_POLICY_START\n{}\nSMALLER_POLICY_END",
        " xzy !".repeat(16000)
    );
    agent.system_prompt = Some(policy.clone());
    set_system_prompt(&pool, &agent.id, &policy).await;
    context.context_config = window(200_000, 100_000, 0);
    create_test_message(&pool, &agent.id, "initial normal model context").await;
    execute(&context, &agent).await;
    let before = llm_requests(&server).await;
    assert!(before[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains(&policy));
    context.model = Arc::new("openai::gpt-6.1-sol".into());
    // About 4,000 more than the least that has room for an excerpt.
    context.context_config.max_tokens = 28_000;
    context.context_config.compact_threshold = 9_600;
    let queued = create_test_message(
        &pool,
        &agent.id,
        "same retained work after smaller selection",
    )
    .await;
    execute(&context, &agent).await;
    let requests = llm_requests(&server).await;
    // Post-turn compaction may follow the normal answer, so pick its stream.
    let final_body = streamed(&requests)
        .last()
        .copied()
        .unwrap_or(requests.last().unwrap());
    let prompt = final_body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("SMALLER_POLICY_START"));
    assert!(!prompt.contains("SMALLER_POLICY_END"));
    assert!(prompt.contains("Bounded context excerpt"));
    assert!(saturn::context::count_tokens(&final_body.to_string()) < 24_000);
    assert!(processed(&pool, &queued.id).await);
    assert_eq!(
        agent_row(&pool, &agent.id).await.system_prompt.as_deref(),
        Some(policy.as_str())
    );
    assert!(
        requests[before.len()..]
            .iter()
            .any(|body| body["stream"] != true),
        "history compaction precedes bounded custom projection"
    );
}

#[tokio::test]
async fn retained_history_pressure_after_compaction_uses_bounded_provider_projection() {
    let (directory, server, _, mut context, agent) = fixture().await;
    context.context_config = window(24_000, 9_600, 20_000);
    for turn in 0..25 {
        let text = format!("history-{turn}: {}", "xzy ! ".repeat(1000));
        let message = if turn % 2 == 0 {
            ChatMessage::user(text)
        } else {
            ChatMessage::assistant(text)
        };
        append(&context.pool, &agent.id, &message, "user:u:Tester").await;
    }
    let latest = "RETAINED_LATEST_WORK_AFTER_COMPACTION";
    let queued = create_test_message(&context.pool, &agent.id, latest).await;
    execute(&context, &agent).await;
    let requests = llm_requests(&server).await;
    let serialized = streamed(&requests)[0].to_string();
    assert!(
        serialized.contains("Bounded historical context after compaction"),
        "{serialized}"
    );
    assert!(serialized.contains(latest));
    assert!(serialized.len() < 1024 * 1024);
    assert!(saturn::context::count_tokens(&serialized) < 24_000);
    assert!(processed(&context.pool, &queued.id).await);
    assert!(file_texts(&directory.path().join("owner"))
        .iter()
        .any(|archived| archived.contains(latest)));
}

#[tokio::test]
async fn trusted_custom_past_eight_mib_safety_ceiling_recovers_with_private_original() {
    let (directory, server, _, mut context, mut agent) = fixture().await;
    let pool = context.pool.clone();
    context.context_config = window(4_000_000, 1_600_000, 0);
    let policy = format!(
        "HARD_CEILING_START\n{}\nHARD_CEILING_END",
        "trusted custom ".repeat(650_000)
    );
    assert!(policy.len() > 8 * 1024 * 1024);
    agent.system_prompt = Some(policy.clone());
    set_system_prompt(&pool, &agent.id, &policy).await;
    let queued = create_test_message(
        &pool,
        &agent.id,
        "retain this work under the finite application safety ceiling",
    )
    .await;
    execute(&context, &agent).await;
    let requests = llm_requests(&server).await;
    let normal = streamed(&requests)[0];
    let prompt = normal["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("HARD_CEILING_START"));
    assert!(!prompt.contains("HARD_CEILING_END"));
    assert!(prompt.contains("Bounded context excerpt"));
    assert!(prompt.contains(&hex::encode(Sha256::digest(policy.as_bytes()))));
    assert!(normal.to_string().len() < 8 * 1024 * 1024);
    assert!(processed(&pool, &queued.id).await);
    assert!(file_texts(&directory.path().join("owner")).contains(&policy));
    assert_eq!(
        agent_row(&pool, &agent.id).await.system_prompt.as_deref(),
        Some(policy.as_str())
    );
}

#[tokio::test]
async fn many_small_history_parts_recover_before_tokenization_or_aggregate_rejection() {
    for (rows, repetitions) in [(12_000, 3), (5_000, 11)] {
        let case = format!("{rows} rows");
        let (directory, server, _, mut context, agent) = fixture().await;
        context.context_config = window(100_000, 40_000, 10_000);
        context.tools_config.max_tool_rounds = 1;
        let mut transaction = context.pool.begin().await.unwrap();
        for row in 0..rows {
            let message = ChatMessage::user(format!(
                "ROW-{row:05}: {}",
                "small authorized historical content ".repeat(repetitions)
            ));
            sqlx::query("INSERT INTO agent_history (id,agent_id,message_json,from_label,seq,created_at) VALUES (?,?,?,?,?,?)")
            .bind(uuid::Uuid::new_v4().to_string()).bind(&agent.id).bind(serde_json::to_string(&message).unwrap()).bind("user:u:Tester").bind(row+1).bind(chrono::Utc::now().timestamp_millis())
            .execute(&mut *transaction).await.unwrap();
        }
        transaction.commit().await.unwrap();
        let queued =
            create_test_message(&context.pool, &agent.id, "LATEST_MANY_SMALL_PARTS_WORK").await;
        execute(&context, &agent).await;
        let requests = llm_requests(&server).await;
        assert!(
            requests.len() > streamed(&requests).len(),
            "{case}: aggregate pressure must go through bounded compaction"
        );
        assert_eq!(streamed(&requests).len(), 1, "{case}");
        let bodies = bodies(&server).await;
        assert!(bodies.iter().all(|body| body.len() < 1024 * 1024), "{case}");
        assert!(
            bodies
                .iter()
                .any(|body| body.contains("LATEST_MANY_SMALL_PARTS_WORK")),
            "{case}"
        );
        assert!(processed(&context.pool, &queued.id).await, "{case}");
        let last_row = format!("ROW-{:05}", rows - 1);
        assert!(
            file_texts(&directory.path().join("owner"))
                .iter()
                .any(|text| text.contains("ROW-00000") && text.contains(&last_row)),
            "{case}: full authorized aggregate must remain retrievable, not silently dropped"
        );
    }
}

#[tokio::test]
async fn unusable_summaries_preserve_work_until_a_later_successful_attempt() {
    for truncated in [false, true] {
        let (directory, server, provider, mut context, agent) = fixture().await;
        let pool = context.pool.clone();
        context.context_config = window(100_000, 1_000, 0);
        context.tools_config.max_tool_rounds = 1;
        let summary = if truncated {
            "unusable partial summary"
        } else {
            ""
        };
        *provider.summary.lock().unwrap() = Some(summary.into());
        if truncated {
            *provider.stop_reason.lock().unwrap() = Some("length".into());
        }
        let original = format!(
            "ORIGINAL_BEFORE_FAILED_SUMMARY\n{}",
            "earlier retained work ".repeat(1200)
        );
        append(
            &pool,
            &agent.id,
            &ChatMessage::user(&original),
            "user:u:Tester",
        )
        .await;
        let before = history_rows(&pool, &agent.id).await;
        let queued =
            create_test_message(&pool, &agent.id, "CURRENT_WORK_REQUIRES_REAL_ANSWER").await;
        let error = execute_err(&context, &agent).await;
        let expected = match &error {
            ExecutorError::Compaction(CompactionError::Truncated { .. }) => truncated,
            ExecutorError::Compaction(CompactionError::NoSummary) => !truncated,
            _ => false,
        };
        assert!(expected, "truncated={truncated}: {error:?}");
        let failed_requests = bodies(&server).await;
        assert_eq!(
            failed_requests.len(),
            4,
            "one initial attempt plus three retries"
        );
        for request in &failed_requests {
            assert_ne!(
                serde_json::from_str::<Value>(request).unwrap()["stream"],
                true
            );
            assert_eq!(
                request, &failed_requests[0],
                "retry must preserve the summary request"
            );
        }
        assert!(!processed(&pool, &queued.id).await);
        let failed_history = history_rows(&pool, &agent.id).await;
        assert!(
            failed_history.starts_with(&before),
            "exhaustion must preserve authoritative history"
        );
        assert!(!failed_history
            .iter()
            .any(|row| row.contains("Acknowledged.")));
        // A later explicit execution gets a fresh budget only after the
        // operator/provider has repaired the cause; no unasked normal fallback.
        *provider.summary.lock().unwrap() =
            Some("Summary retained. CURRENT_WORK_REQUIRES_REAL_ANSWER.".into());
        *provider.stop_reason.lock().unwrap() = None;
        execute(&context, &agent).await;
        let requests = llm_requests(&server).await;
        let streamed = streamed(&requests);
        assert_eq!(streamed.len(), 1);
        let normal = streamed[0].to_string();
        assert!(normal.contains("CURRENT_WORK_REQUIRES_REAL_ANSWER"));
        assert!(saturn::context::count_tokens(&normal) < 100_000);
        assert!(normal.len() < 1024 * 1024);
        assert!(processed(&pool, &queued.id).await);
        let after = history_rows(&pool, &agent.id).await;
        assert!(
            after.iter().any(|row| row.contains("COMPACTED HISTORY")),
            "only the later successful summary may replace source rows"
        );
        assert!(
            after.iter().any(|row| row.contains("Acknowledged.")),
            "only the actual provider answer justifies ACK"
        );
        assert!(!after.iter().any(|row| row.contains("Turn ended early:")));
        assert!(file_texts(&directory.path().join("owner"))
            .iter()
            .any(|text| text.contains("ORIGINAL_BEFORE_FAILED_SUMMARY")));
    }
}

#[tokio::test]
async fn failed_compactions_halt_once_and_retry_never_drops_history_or_acks() {
    // (failure, seeded row, halt note, retry notices, provider calls)
    // Safe provider calls get exactly three extra attempts. An uncertain
    // commit gets no whole-compaction replay and no normal-turn fallback.
    let retained = "retained source for provider recovery ".repeat(500);
    for (failure, row, note, notices, calls) in [
        (
            "archive",
            "previous context ".repeat(900),
            Some("Context ingress:"),
            0,
            0,
        ),
        ("provider_auth", retained.clone(), None, 1, 4),
        ("provider_refusal", retained.clone(), None, 1, 4),
        ("database_commit", retained.clone(), None, 0, 1),
    ] {
        let (directory, server, app, state, client, mut agent) = dispatch_fixture(100_000).await;
        let pool = &state.pool;
        let api = Api::login(&app, "Tester").await;
        let provider = Provider::default();
        server.reset().await;
        match failure {
            "provider_refusal" => {
                *provider.stop_reason.lock().unwrap() = Some("refusal".into());
                *provider.summary.lock().unwrap() = Some(String::new());
                agent.model = Some("anthropic::claude-opus-5-5".into());
                set_model(pool, &agent.id, "anthropic::claude-opus-5-5").await;
            }
            "provider_auth" => *provider.summary_status.lock().unwrap() = Some(401),
            _ => {}
        }
        Mock::given(method("POST"))
            .respond_with(provider.clone())
            .mount(&server)
            .await;
        // An archive root that does not exist fails ingress before any call.
        let root = directory.path().join("provider-owner");
        if failure != "archive" {
            std::fs::create_dir(&root).unwrap();
        }
        let mut context = super::redispatch_skip::executor_for(
            pool.clone(),
            format!("{}/", server.uri()),
            agent.model.as_deref().unwrap(),
        );
        context.provider_keys = state.provider_keys.clone();
        context.workspace_dir = Some(root.clone());
        context.uploads_dir = state.config.uploads.dir.clone();
        context.context_config = window(100_000, 1_000, 0);
        context.client = client;
        for _ in 0..8 {
            append(pool, &agent.id, &ChatMessage::user(&row), "user:u:Tester").await;
        }
        let before = history_rows(pool, &agent.id).await;
        if failure == "database_commit" {
            exec(pool, "CREATE TRIGGER reject_compaction_delete BEFORE DELETE ON agent_history BEGIN SELECT RAISE(ABORT,'synthetic compaction storage failure'); END;", &[]).await;
        }
        let queued = create_test_message(pool, &agent.id, "unfinished new work").await;
        set_executing(pool, &agent.id).await;
        let error = execute_err(&context, &agent).await;
        let expected = match &error {
            ExecutorError::Compaction(CompactionError::Ingress(_)) => "archive",
            ExecutorError::Compaction(CompactionError::Llm(_)) => "provider_auth",
            ExecutorError::Compaction(CompactionError::Refusal { .. }) => "provider_refusal",
            ExecutorError::Compaction(CompactionError::Database(_)) => "database_commit",
            _ => "none",
        };
        assert_eq!(expected, failure, "got {error:?}");
        saturn::dispatcher::finalize_terminal_outcome_with_binding(
            pool,
            &state.events,
            &state.config.workspace,
            &state.interrupt_map,
            &agent.id,
            agent.model.as_deref(),
            None,
            false,
            &error,
        )
        .await;
        let halted = wait_for_status(pool, &agent.id, db::AgentStatus::Errored).await;
        let message = halted.error_message.as_deref().unwrap();
        assert!(
            !message.contains(saturn::dispatcher::COMPACTION_HALT_MESSAGE),
            "{failure}: a failed compaction is not history loss repair: {message}"
        );
        if let Some(note) = note {
            assert!(message.contains(note), "{failure}: {message}");
        }
        assert!(
            db::list_ready_agents(pool)
                .await
                .unwrap()
                .iter()
                .all(|ready| ready.agent.id != agent.id),
            "{failure}"
        );
        assert!(!processed(pool, &queued.id).await, "{failure}");
        let after_failure = history_rows(pool, &agent.id).await;
        assert!(
            after_failure.starts_with(&before),
            "{failure}: failed compaction may not delete or rewrite any original source row"
        );
        let notice_rows = &after_failure[before.len()..];
        assert_eq!(notice_rows.len(), notices, "{failure}");
        for row in notice_rows {
            let notice: ChatMessage = serde_json::from_str(row).unwrap();
            assert_eq!(notice.role, genai::chat::ChatRole::System, "{failure}");
            let text = notice.content.first_text().unwrap();
            assert!(
                text.contains("Provider error:") && text.contains("Retrying"),
                "{failure}: {text}"
            );
        }
        let requests = bodies(&server).await;
        assert_eq!(requests.len(), calls, "{failure}");
        assert!(
            requests.iter().all(|body| body == &requests[0]),
            "{failure}"
        );
        assert!(
            requests
                .iter()
                .all(|body| serde_json::from_str::<Value>(body).unwrap()["stream"] != true),
            "{failure}"
        );
        let retry = format!("/api/v1/agents/{}/retry", agent.id);
        let retried = api.call(Method::POST, &retry, None).await.ok();
        assert_eq!(retried["history_rows_dropped"], 0, "{failure}");
        assert_eq!(
            agent_row(pool, &agent.id).await.status,
            db::AgentStatus::Idle,
            "{failure}"
        );
        assert_eq!(
            history_rows(pool, &agent.id).await,
            after_failure,
            "{failure}: retry must not use the destructive compaction escape hatch"
        );
        assert!(!processed(pool, &queued.id).await, "{failure}");
        match failure {
            "archive" => std::fs::create_dir(&root).unwrap(),
            "database_commit" => {
                exec(pool, "DROP TRIGGER reject_compaction_delete", &[]).await;
            }
            _ => {}
        }
        *provider.summary.lock().unwrap() = None;
        *provider.stop_reason.lock().unwrap() = None;
        *provider.summary_status.lock().unwrap() = None;
        execute(&context, &agent_row(pool, &agent.id).await).await;
        assert!(
            processed(pool, &queued.id).await,
            "{failure}: after explicit retry and repair, the retained delivery must answer"
        );
        assert!(
            history_rows(pool, &agent.id)
                .await
                .iter()
                .any(|row| row.contains("Acknowledged.")),
            "{failure}"
        );
    }
}

/// Anthropic stand-in for long tool loops: scripted streamed rounds, then a
/// "LOOP_DONE" answer; non-streamed requests are counted summaries. With
/// `usage`, each round reports that fraction of the request bytes as input.
#[derive(Clone, Default)]
struct ClaudeLoop {
    rounds: Arc<Mutex<VecDeque<String>>>,
    summaries: Arc<Mutex<usize>>,
    usage: Option<(usize, usize)>,
}

impl Respond for ClaudeLoop {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] != true {
            *self.summaries.lock().unwrap() += 1;
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"summary", "type":"message", "role":"assistant", "model":body["model"],
                "content":[{"type":"text", "text":"Summary retained."}],
                "stop_reason":"end_turn", "stop_sequence":null,
                "usage":{"input_tokens":1, "output_tokens":2}
            }));
        }
        let mut round =
            self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| {
                anthropic_sse(&[json!({"type":"text", "text":"LOOP_DONE"})], None)
            });
        if let Some((numerator, denominator)) = self.usage {
            let reported = request.body.len() * numerator / denominator;
            round = round.replacen(
                "\"input_tokens\":3",
                &format!("\"input_tokens\":{reported}"),
                1,
            );
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(round)
    }
}

/// One Claude tool round: optional signed thinking, `texts` visible parts
/// (each under the per-part ingress bound), then a `search_agents` call.
fn claude_round(round: usize, thinking: Option<&str>, texts: usize) -> String {
    let text = "record the orchestration outcome for the owner. ".repeat(100);
    let mut blocks = Vec::new();
    if let Some(thinking) = thinking {
        blocks.push(
            json!({"type":"thinking", "thinking":format!("{round}: {thinking}"),
            "signature":format!("signature-{round}")}),
        );
    }
    blocks.extend(
        (0..texts).map(|part| json!({"type":"text", "text":format!("{round}.{part}: {text}")})),
    );
    blocks.push(json!({"type":"tool_use", "id":format!("toolu_{round}"),
        "name":"search_agents", "input":{"query":"continuity"}}));
    anthropic_sse(&blocks, None)
}

/// Runs one turn of `model` on `payload` against `responder`, after
/// `configure`, and asserts it completed every `remaining` scripted round.
/// Returns the request bodies and the token ratio it ended with.
async fn loop_turn(
    model: &str,
    payload: &str,
    responder: impl Respond + 'static,
    remaining: &Mutex<VecDeque<impl Sized>>,
    configure: impl FnOnce(&mut ExecutorContext, &db::Agent),
) -> (Vec<String>, f64) {
    let (_directory, server, mut context, agent) = fixture_with(model, responder).await;
    configure(&mut context, &agent);
    let queued = create_test_message(&context.pool, &agent.id, payload).await;
    let ratio = context.token_ratio.clone();
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context
        .execute(agent.clone(), receiver)
        .await
        .expect("an over-budget tool loop must compact, not halt");
    assert!(remaining.lock().unwrap().is_empty());
    let history = db::get_history_messages(&context.pool, &agent.id)
        .await
        .unwrap();
    assert!(serde_json::to_string(&history)
        .unwrap()
        .contains("LOOP_DONE"));
    assert!(processed(&context.pool, &queued.id).await);
    (bodies(&server).await, ratio.get())
}

/// One Claude turn of `rounds` signed-thinking tool calls; asserts it
/// completes through real compactions (never the last-resort projection) and
/// returns the number of summaries it needed.
async fn signed_loop_completes(
    max_tokens: usize,
    compact_threshold: usize,
    rounds: usize,
    thinking_repeat: usize,
    text_blocks: usize,
) -> usize {
    let provider = ClaudeLoop::default();
    let thinking = "weigh the next orchestration step carefully. ".repeat(thinking_repeat);
    provider
        .rounds
        .lock()
        .unwrap()
        .extend((0..rounds).map(|round| claude_round(round, Some(&thinking), text_blocks)));
    let (bodies, _) = loop_turn(
        "claude-opus-4-8",
        "LONG_SIGNED_LOOP",
        provider.clone(),
        &provider.rounds,
        |context, _| {
            context.reasoning_effort = Arc::new("high".into());
            set_key(context, ProviderName::Anthropic);
            context.context_config = window(max_tokens, compact_threshold, 2_000);
        },
    )
    .await;
    assert!(!bodies
        .iter()
        .any(|body| body.contains("Bounded historical context")));
    let summaries = *provider.summaries.lock().unwrap();
    summaries
}

#[tokio::test]
async fn long_signed_thinking_turn_compacts_repeatedly_instead_of_halting() {
    // A signed-thinking turn crossing the threshold a third time must compact
    // again: the last-resort projection refuses signed history and halts.
    // Production default shape: threshold == input budget (43k window - 20k
    // reservation), 3k above the least that fits the tail beside the prompt.
    assert!(signed_loop_completes(43_000, 23_000, 30, 500, 0).await >= 3);
}

#[tokio::test]
async fn compaction_runs_before_a_threshold_above_the_input_budget() {
    // The input budget (window minus output reservation) caps the trigger: a
    // 26k window and 30k threshold floor the reservation at 1,024, leaving a
    // 24,976-token budget a raw 30k trigger could never reach.
    // Growth is replayed visible text, so the request itself crosses it.
    assert!(signed_loop_completes(26_000, 30_000, 16, 1, 3).await >= 1);
}

/// One Claude turn of ten growing tool rounds on a 400k window with
/// `threshold`, starting from `start_ratio`; returns the summaries it needed
/// and the ratio it ended with.
async fn usage_loop(
    threshold: usize,
    usage: Option<(usize, usize)>,
    start_ratio: f64,
) -> (usize, f64) {
    let provider = ClaudeLoop {
        usage,
        ..Default::default()
    };
    provider
        .rounds
        .lock()
        .unwrap()
        .extend((0..10).map(|round| claude_round(round, None, 2)));
    let (bodies, ratio) = loop_turn(
        "claude-opus-4-8",
        "USAGE_LOOP",
        provider.clone(),
        &provider.rounds,
        |context, _| {
            set_key(context, ProviderName::Anthropic);
            context.context_config = window(400_000, threshold, 2_000);
            context.token_ratio = TokenRatio::new(start_ratio);
        },
    )
    .await;
    let summaries = *provider.summaries.lock().unwrap();
    if summaries == 0 {
        assert!(bodies.iter().any(|body| body.contains("toolu_9")));
    }
    (summaries, ratio)
}

#[tokio::test]
async fn real_prompt_usage_triggers_compaction_cl100k_alone_misses() {
    // Usage reports ~2.3-2.5x the counted request: the history never reaches
    // a 60k threshold in cl100k, but the provider's own count does.
    assert_eq!(usage_loop(60_000, None, 1.0).await, (0, 1.0));
    let (summaries, ratio) = usage_loop(60_000, Some((1, 2)), 1.0).await;
    assert!(summaries >= 1);
    assert!(ratio > 2.0, "{ratio}");
}

#[tokio::test]
async fn real_prompt_usage_below_cl100k_defers_compaction() {
    // Usage reports ~0.6x the counted request: cl100k alone crosses a 25k
    // threshold, but the provider's own count stays under it.
    assert!(usage_loop(25_000, None, 1.0).await.0 >= 1);
    let (summaries, ratio) = usage_loop(25_000, Some((1, 8)), 1.0).await;
    assert_eq!(summaries, 0);
    assert!(ratio < 1.0, "{ratio}");
}

/// OpenAI-protocol twin of [`ClaudeLoop`] (OpenRouter and other
/// OpenAI-compatible gateways): ten growing tool rounds whose trailing
/// `choices: []` chunk reports `prompt_tokens` as `numerator / denominator` of
/// the request body's bytes, only when the request asked for usage.
#[derive(Clone, Default)]
struct OpenAiUsageLoop {
    rounds: Arc<Mutex<VecDeque<usize>>>,
    summaries: Arc<Mutex<usize>>,
    usage_requests: Arc<Mutex<usize>>,
    usage: Option<(usize, usize)>,
}

impl Respond for OpenAiUsageLoop {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].clone();
        if body["stream"] != true {
            *self.summaries.lock().unwrap() += 1;
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"summary", "object":"chat.completion", "created":0, "model":model,
                "choices":[{"index":0, "message":{"role":"assistant", "content":"Summary retained."}, "finish_reason":"stop"}],
                "usage":{"prompt_tokens":1, "completion_tokens":1, "total_tokens":2}
            }));
        }
        let asked = body["stream_options"]["include_usage"] == true;
        if asked {
            *self.usage_requests.lock().unwrap() += 1;
        }
        let text = "record the orchestration outcome for the owner. ".repeat(100);
        let mut stream = match self.rounds.lock().unwrap().pop_front() {
            Some(round) => openai_chat_sse(
                &format!("{round}.0: {text}\n{round}.1: {text}"),
                &[openai_tool_call(
                    0,
                    &format!("call_{round}"),
                    "search_agents",
                    json!({"query":"continuity"}),
                )],
            ),
            None => openai_chat_sse("LOOP_DONE", &[]),
        };
        if let (true, Some((numerator, denominator))) = (asked, self.usage) {
            let reported = request.body.len() * numerator / denominator;
            let usage = json!({"id":"usage-loop", "object":"chat.completion.chunk", "created":0,
                "model":model, "choices":[],
                "usage":{"prompt_tokens":reported, "completion_tokens":1, "total_tokens":reported + 1}});
            let done = stream.strip_suffix("data: [DONE]\n\n").unwrap();
            stream = format!("{done}data: {usage}\n\ndata: [DONE]\n\n");
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(stream)
    }
}

/// One OpenAI-protocol turn of ten growing tool rounds on a 400k window with
/// `threshold`, starting from `start_ratio` (`None`: the agent's default for
/// `model`); returns the summaries it needed, the ratio it ended with, and how
/// many streamed requests asked for usage.
async fn openai_usage_loop(
    model: &str,
    key: Option<ProviderName>,
    threshold: usize,
    usage: Option<(usize, usize)>,
    start_ratio: Option<f64>,
) -> (usize, f64, usize) {
    let provider = OpenAiUsageLoop {
        usage,
        ..Default::default()
    };
    provider.rounds.lock().unwrap().extend(0..10);
    let rounds = &provider.rounds;
    let (bodies, ratio) = loop_turn(
        model,
        "USAGE_LOOP",
        provider.clone(),
        rounds,
        |context, agent| {
            if let Some(key) = key {
                set_key(context, key);
            }
            context.context_config = window(400_000, threshold, 2_000);
            context.token_ratio = match start_ratio {
                Some(ratio) => TokenRatio::new(ratio),
                None => TokenRatio::for_agent(&agent.id, model),
            };
        },
    )
    .await;
    let summaries = *provider.summaries.lock().unwrap();
    if summaries == 0 {
        assert!(bodies.iter().any(|body| body.contains("call_9")));
    }
    let usage_requests = *provider.usage_requests.lock().unwrap();
    (summaries, ratio, usage_requests)
}

const OPENROUTER_CLAUDE: &str = "open_router::anthropic/claude-sonnet-4.5";

#[tokio::test]
async fn openrouter_claude_usage_triggers_compaction_cl100k_alone_misses() {
    // cl100k alone never reaches a 60k threshold; OpenRouter's native Claude
    // count (~2.3-2.5x) does, once the stream asks for usage.
    let (summaries, ratio, asked) =
        openai_usage_loop(OPENROUTER_CLAUDE, None, 60_000, None, Some(1.0)).await;
    assert_eq!((summaries, ratio), (0, 1.0));
    assert!(asked > 0, "usage must be requested");
    let (summaries, ratio, _) =
        openai_usage_loop(OPENROUTER_CLAUDE, None, 60_000, Some((1, 2)), Some(1.0)).await;
    assert!(summaries >= 1);
    assert!(ratio > 2.0, "{ratio}");
}

#[tokio::test]
async fn openrouter_claude_starts_at_the_claude_default_ratio() {
    // Before any reading, Claude via OpenRouter budgets at 2.0 like native
    // Anthropic, so the same history crosses 60k without usage.
    let (summaries, ratio, _) =
        openai_usage_loop(OPENROUTER_CLAUDE, None, 60_000, None, None).await;
    assert_eq!(ratio, saturn::context::calibration::CLAUDE_DEFAULT_RATIO);
    assert!(summaries >= 1);
}

#[tokio::test]
async fn non_claude_provider_usage_calibrates_and_defers_compaction() {
    // A non-Claude OpenAI model reporting ~0.6x the counted request: cl100k
    // alone crosses a 25k threshold, its own count stays under it.
    let key = Some(ProviderName::OpenAI);
    let (summaries, ratio, _) = openai_usage_loop("openai::gpt-4o", key, 25_000, None, None).await;
    assert_eq!(ratio, 1.0);
    assert!(summaries >= 1);
    let (summaries, ratio, asked) =
        openai_usage_loop("openai::gpt-4o", key, 25_000, Some((1, 8)), None).await;
    assert!(asked > 0, "usage must be requested");
    assert_eq!(summaries, 0);
    assert!(ratio < 1.0, "{ratio}");
}
