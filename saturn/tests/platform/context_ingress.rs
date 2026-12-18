use crate::common::{create_test_agent, create_test_message, test_pool};
use genai::chat::ChatMessage;
use saturn::db::{self, MessageSender, MessageType, Urgency};
use saturn::executor::ExecutorContext;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Clone, Default)]
struct Provider(
    Arc<Mutex<VecDeque<(String, Value)>>>,
    Arc<Mutex<Option<String>>>,
    Arc<Mutex<Option<String>>>,
    Arc<Mutex<Option<u16>>>,
);

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap();
        if request.url.path().ends_with("/messages") {
            if body["stream"] != true {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "id":"summary", "type":"message", "role":"assistant", "model":model,
                    "content":[{"type":"text", "text":self.1.lock().unwrap().clone().unwrap_or_else(|| "Summary retained.".into())}], "stop_reason":self.2.lock().unwrap().clone().unwrap_or_else(|| "end_turn".into()), "stop_sequence":null,
                    "usage":{"input_tokens":1,"output_tokens":2}
                }));
            }
            let frames = [
                (
                    "message_start",
                    json!({"type":"message_start","message":{"id":"answer","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Acknowledged."}}),
                ),
                (
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":0}),
                ),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ];
            return ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    frames
                        .into_iter()
                        .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
                        .collect::<String>(),
                );
        }
        if body["stream"] != true {
            if let Some(status) = *self.3.lock().unwrap() {
                return ResponseTemplate::new(status).set_body_json(json!({"error":{"message":"synthetic provider auth failure","type":"authentication_error"}}));
            }
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"summary", "object":"chat.completion", "model":model,
                "choices":[{"index":0,"message":{"role":"assistant","content":self.1.lock().unwrap().clone().unwrap_or_else(|| "Summary retained.".into())},"finish_reason":self.2.lock().unwrap().clone().unwrap_or_else(|| "stop".into())}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
            }));
        }
        let (delta, finish) = match self.0.lock().unwrap().pop_front() {
            Some((name, args)) => (
                json!({"role":"assistant","tool_calls":[{"index":0,"id":format!("call_{}", uuid::Uuid::new_v4().simple()),"type":"function","function":{"name":name,"arguments":args.to_string()}}]}),
                "tool_calls",
            ),
            None => (
                json!({"role":"assistant","content":"Acknowledged."}),
                "stop",
            ),
        };
        let frame = |delta: Value, reason: Option<&str>| json!({"id":"ingress", "object":"chat.completion.chunk", "created":0,"model":model,"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                frame(delta, None),
                frame(json!({}), Some(finish))
            ))
    }
}

async fn fixture() -> (
    tempfile::TempDir,
    MockServer,
    Provider,
    ExecutorContext,
    db::Agent,
) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("uploads")).unwrap();
    std::fs::create_dir(directory.path().join("owner")).unwrap();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Owner", None).await;
    let server = MockServer::start().await;
    let provider = Provider::default();
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(provider.clone())
        .mount(&server)
        .await;
    let mut context =
        super::redispatch_skip::executor_for(pool, format!("{}/", server.uri()), "openai::gpt-4o");
    context.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::OpenAI,
        "hermetic-key".into(),
    );
    context.uploads_dir = directory.path().join("uploads").to_str().unwrap().into();
    context.workspace_dir = Some(directory.path().join("owner"));
    context.skills_config.enabled = false;
    context.tools_config.bash.user = None;
    (directory, server, provider, context, agent)
}

async fn execute(context: &ExecutorContext, agent: &db::Agent) {
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context.execute(agent.clone(), receiver).await.unwrap();
}

async fn attach(
    context: &ExecutorContext,
    agent: &db::Agent,
    sender: MessageSender,
    path: &Path,
    payload: &str,
) {
    db::create_message(
        &context.pool,
        &sender,
        &agent.id,
        MessageType::Standard,
        Urgency::Normal,
        None,
        payload,
        None,
        Some(&[path.to_str().unwrap().into()]),
    )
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

#[tokio::test]
async fn both_scouts_reuse_the_parent_request_through_its_history_breakpoint() {
    use genai::resolver::{AuthData, ServiceTargetResolver};
    use saturn::skills::scout::{spawn_scout_fork, Review};

    for model in ["anthropic::claude-opus-4-8", "openai::gpt-5.6"] {
        let (_dir, server, _, mut ctx, parent) = fixture().await;
        ctx.model = Arc::new(model.into());
        ctx.skills_config.enabled = true;
        ctx.workspace_config.enabled = false;
        ctx.provider_keys.write().unwrap().set(
            saturn::provider_keys::ProviderName::Anthropic,
            "hermetic-key".into(),
        );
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
            let fork = db::get_agent(&ctx.pool, &id).await.unwrap().unwrap();
            assert_ne!(fork.title, parent.title);
            execute(&ctx, &fork).await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        let chat: Value = requests[0].body_json().unwrap();
        let prefix = chat["messages"].as_array().unwrap();
        let boundary = &prefix.last().unwrap()["content"][0];
        if openai {
            assert_eq!(chat["prompt_cache_key"], parent.id);
            assert_eq!(boundary["prompt_cache_breakpoint"]["mode"], "explicit");
        } else {
            assert_eq!(chat["system"][0]["cache_control"]["type"], "ephemeral");
            assert_eq!(boundary["cache_control"]["type"], "ephemeral");
        }
        for request in &requests[1..] {
            let scout: Value = request.body_json().unwrap();
            for field in ["tools", "system", "prompt_cache_key"] {
                assert_eq!(chat[field], scout[field], "{model}: {field}");
            }
            let messages = scout["messages"].as_array().unwrap();
            assert!(messages.starts_with(prefix));
            assert_eq!(messages[prefix.len()]["role"], "assistant");
            assert_eq!(messages[prefix.len() + 1]["role"], "user");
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
    provider
        .0
        .lock()
        .unwrap()
        .push_back(("search_agents".into(), json!({"query":"synthetic"})));
    execute(&ctx, &parent).await;
    let reviews = db::list_ready_agents(&ctx.pool).await.unwrap();
    assert_eq!(reviews.len(), 2);
    assert_eq!(reviews.iter().filter(|r| r.agent.is_skill_scout).count(), 1);
    assert_ne!(
        reviews[0].agent.spawn_callback_id,
        reviews[1].agent.spawn_callback_id
    );
    let before = serde_json::to_value(
        db::get_history_messages(&ctx.pool, &parent.id)
            .await
            .unwrap(),
    )
    .unwrap();
    for r in reviews {
        let fork = r.agent;
        assert_eq!(
            fork.ephemeral_parent_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(
            db::live_tool_scout_parent(&ctx.pool, &fork.id)
                .await
                .unwrap()
                .is_some(),
            !fork.is_skill_scout
        );
        execute(&ctx, &fork).await;
        assert_eq!(
            db::get_agent(&ctx.pool, &fork.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            db::AgentStatus::Terminated
        );
        assert!(db::live_tool_scout_parent(&ctx.pool, &fork.id)
            .await
            .unwrap()
            .is_none());
    }
    // Neither fork's prose nor a third review becomes a parent delivery.
    assert_eq!(
        serde_json::to_value(
            db::get_history_messages(&ctx.pool, &parent.id)
                .await
                .unwrap()
        )
        .unwrap(),
        before
    );
    assert!(db::list_ready_agent_candidates(&ctx.pool)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn actual_requests_reference_initial_queued_agent_and_replayed_text_attachments() {
    let (directory, server, provider, mut context, agent) = fixture().await;
    let sender = create_test_agent(&context.pool, "Sender", None).await;
    let mut originals = Vec::new();
    for extension in ["txt", "log", "py", "html", "json", "rs", "unknown"] {
        let path = directory
            .path()
            .join("uploads")
            .join(format!("small.{extension}"));
        let contents = format!("PRIVATE_AUTOMATIC_BODY_{extension}_9e07");
        std::fs::write(&path, &contents).unwrap();
        attach(
            &context,
            &agent,
            MessageSender::User("user1".into()),
            &path,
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
    for (path, _) in &originals[..3] {
        attach(
            &context,
            &agent,
            MessageSender::Agent(sender.id.clone()),
            path,
            "queued [attachment:1]",
        )
        .await;
    }
    for _ in 0..3 {
        execute(&context, &agent).await;
    }
    context.model = Arc::new("openai::gpt-4.1".into());
    create_test_message(&context.pool, &agent.id, "after model switch").await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    assert!(requests.last().unwrap().contains("gpt-4.1"));
    assert!(requests
        .iter()
        .any(|body| body.contains("From: Sender (agent:")));
    for (path, original) in &originals {
        assert!(requests
            .last()
            .unwrap()
            .contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(requests.iter().all(|request| !request.contains(original)));
        assert_eq!(std::fs::read_to_string(path).unwrap(), *original);
    }
    provider
        .0
        .lock()
        .unwrap()
        .push_back(("read_upload".into(), json!({"filename":"small.txt"})));
    create_test_message(&context.pool, &agent.id, "explicit read").await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    assert!(requests.last().unwrap().contains(&originals[0].1));
    assert!(requests.last().unwrap().contains("tool_call_id"));
}

#[tokio::test]
async fn actual_requests_bound_original_html_and_tools_in_the_owner_workspace() {
    let (directory, server, provider, context, agent) = fixture().await;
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
    let archived: Vec<_> = std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(archived.len(), 1);
    assert_eq!(std::fs::read_to_string(&archived[0]).unwrap(), original);
    assert_eq!(
        std::fs::read_dir(directory.path().join("uploads"))
            .unwrap()
            .count(),
        0
    );
    assert!(request.contains(archived[0].to_str().unwrap()));
    assert!(!request.contains("[File: context-"));

    let tool_path = directory.path().join("owner/large.txt");
    let tool_original = format!("PRIVATE_TOOL_ORIGINAL\n{}", "B".repeat(300_000));
    std::fs::write(&tool_path, &tool_original).unwrap();
    provider.0.lock().unwrap().push_back((
        "read_file".into(),
        json!({"path":tool_path,"offset":1,"limit":2}),
    ));
    create_test_message(&context.pool, &agent.id, "explicit large tool read").await;
    execute(&context, &agent).await;
    assert!(bodies(&server).await.last().unwrap().len() < 1024 * 1024);
    let archives: Vec<_> = std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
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
    assert!(
        preserved_tool,
        "artifacts={:?}, request={}",
        archives,
        bodies(&server).await.last().unwrap()
    );
    assert_eq!(
        std::fs::read_dir(directory.path().join("uploads"))
            .unwrap()
            .count(),
        0
    );

    provider.0.lock().unwrap().push_back((
        "read_file".into(),
        json!({"path":tool_path,"offset":1,"limit":1}),
    ));
    create_test_message(&context.pool, &agent.id, "bounded read of original").await;
    execute(&context, &agent).await;
    let request = bodies(&server).await.pop().unwrap();
    assert!(request.contains("PRIVATE_TOOL_ORIGINAL"));
}

#[tokio::test]
async fn legacy_text_replay_and_compaction_requests_remain_bounded() {
    let (directory, server, _, mut context, agent) = fixture().await;
    context.context_config.compact_tail_tokens = 0;
    let file = directory.path().join("uploads/tiny.py");
    std::fs::write(&file, "PRIVATE_LEGACY_BODY").unwrap();
    let old_html = directory.path().join("uploads/old.html");
    std::fs::write(&old_html, "<html>PRIVATE_LEGACY_HTML_BODY</html>").unwrap();
    let queued = db::create_message(
        &context.pool,
        &MessageSender::User("user1".into()),
        &agent.id,
        MessageType::Standard,
        Urgency::Normal,
        None,
        "legacy attachment",
        None,
        Some(&[
            file.to_str().unwrap().into(),
            old_html.to_str().unwrap().into(),
        ]),
    )
    .await
    .unwrap();
    let legacy = genai::chat::MessageContent::from_parts(vec![
        genai::chat::ContentPart::Text("before".into()),
        genai::chat::ContentPart::Text(
            "\n--- File: tiny.py ---\nPRIVATE_LEGACY_BODY\n--- End file ---".into(),
        ),
        genai::chat::ContentPart::from_binary_base64(
            "text/html",
            {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .encode("<html>PRIVATE_LEGACY_HTML_BODY</html>")
            },
            Some("old.html".into()),
        ),
        genai::chat::ContentPart::Text("after".into()),
    ]);
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::user(legacy),
        Some(&queued.id),
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    db::mark_messages_processed(&context.pool, &[queued.id])
        .await
        .unwrap();
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::assistant("ok"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    create_test_message(&context.pool, &agent.id, "replay").await;
    execute(&context, &agent).await;
    assert!(bodies(&server)
        .await
        .iter()
        .all(|request| !request.contains("PRIVATE_LEGACY_BODY")
            && !request.contains("PRIVATE_LEGACY_HTML_BODY")
            && !request.contains("PGh0bWw+UFJJVkFURV9MRUdBQ1lfSFRNTF9CT0RZPC9odG1sPg==")));
    let original = format!("<html>{}</html>", "A".repeat(31_080_026));
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::user(&original),
        None,
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    for _ in 0..300 {
        db::append_history_message(
            &context.pool,
            &agent.id,
            &ChatMessage::user("context to retain ".repeat(20)),
            None,
            Some("user:u:Tester"),
        )
        .await
        .unwrap();
    }
    context.compact(&agent.id, 200_000, None).await.unwrap();
    let requests = bodies(&server).await;
    assert!(requests.iter().all(|body| body.len() < 1024 * 1024));
    assert!(requests.last().unwrap().contains("Bounded context excerpt"));
    let history = db::get_history_messages(&context.pool, &agent.id)
        .await
        .unwrap();
    assert!(serde_json::to_string(&history)
        .unwrap()
        .contains("Full original:"));
    assert!(std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .any(|entry| std::fs::read(entry.unwrap().path()).unwrap() == original.as_bytes()));
}

#[tokio::test]
async fn inherited_private_pointer_does_not_grant_or_republish_file_access() {
    let (directory, server, provider, mut context, parent) = fixture().await;
    let original = "PARENT_PRIVATE_ORIGINAL";
    let parent_file = directory.path().join("owner/private.txt");
    std::fs::write(&parent_file, original).unwrap();
    db::append_history_message(
        &context.pool,
        &parent.id,
        &ChatMessage::user(format!(
            "Private original at {}; current file authorization required",
            parent_file.display()
        )),
        None,
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    let snapshot = db::get_latest_history_rowid(&context.pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &context.pool,
        "Fork",
        None,
        Some(&parent.id),
        None,
        None,
        None,
        None,
        &parent.id,
        snapshot,
    )
    .await
    .unwrap();
    std::fs::create_dir(directory.path().join("fork")).unwrap();
    context.workspace_dir = Some(directory.path().join("fork"));
    context.protected_paths = Arc::new(saturn::tools::protected::ProtectedPaths::from_config(&[
        directory.path().join("owner").to_str().unwrap().into(),
    ]));
    provider
        .0
        .lock()
        .unwrap()
        .push_back(("read_file".into(), json!({"path":parent_file})));
    create_test_message(&context.pool, &fork.id, "attempt explicit inherited read").await;
    execute(&context, &fork).await;
    let requests = bodies(&server).await;
    assert!(requests.iter().all(|body| !body.contains(original)));
    assert!(
        requests.last().unwrap().contains("Path is protected"),
        "{}",
        requests.last().unwrap()
    );
    assert_eq!(
        std::fs::read_dir(directory.path().join("uploads"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(directory.path().join("fork"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn aggregate_text_bound_preserves_originals_before_provider_serialization() {
    let (directory, server, _, context, agent) = fixture().await;
    for _ in 0..30 {
        db::create_message(
            &context.pool,
            &MessageSender::User("user1".into()),
            &agent.id,
            MessageType::Standard,
            Urgency::Normal,
            None,
            &"A".repeat(40_000),
            None,
            None,
        )
        .await
        .unwrap();
    }
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|request| request.len() < 1024 * 1024));
    assert!(requests.last().unwrap().contains("Bounded context excerpt"));
    assert!(std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .any(|entry| std::fs::read_to_string(entry.unwrap().path())
            .unwrap()
            .contains(&"A".repeat(40_000))));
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
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    let error = context.execute(agent, receiver).await.unwrap_err();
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
    *provider.1.lock().unwrap() = Some(original.clone());
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::user("earlier history".repeat(100)),
        None,
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    let history = context.compact(&agent.id, 200_000, None).await.unwrap();
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(serialized.len() < 64 * 1024);
    assert!(serialized.contains("Bounded context excerpt"));
    assert!(
        serialized.contains(&hex::encode(Sha256::digest(original.as_bytes()))),
        "{}",
        serialized.chars().take(1200).collect::<String>()
    );
    assert!(std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .any(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap() == original));
    assert_eq!(bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn copied_and_promoted_legacy_attachments_keep_provenance_after_source_compaction() {
    use genai::chat::{ContentPart, MessageContent};
    let (directory, server, _, mut context, source) = fixture().await;
    context.context_config.compact_tail_tokens = 0;
    let file = directory.path().join("uploads/legacy.py");
    let original = "PRIVATE_COPIED_LEGACY_17a8";
    std::fs::write(&file, original).unwrap();
    let queued = db::create_message(
        &context.pool,
        &MessageSender::User("u".into()),
        &source.id,
        MessageType::Standard,
        Urgency::Normal,
        None,
        "legacy",
        None,
        Some(&[file.to_str().unwrap().into()]),
    )
    .await
    .unwrap();
    db::append_history_message(
        &context.pool,
        &source.id,
        &ChatMessage::user(MessageContent::from_parts(vec![
            ContentPart::Text("legacy".into()),
            ContentPart::Text(format!(
                "\n--- File: legacy.py ---\n{original}\n--- End file ---"
            )),
        ])),
        Some(&queued.id),
        Some("user:u:Tester"),
    )
    .await
    .unwrap();
    db::mark_messages_processed(&context.pool, std::slice::from_ref(&queued.id))
        .await
        .unwrap();
    db::append_history_message(
        &context.pool,
        &source.id,
        &ChatMessage::assistant("settled"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let copied = db::duplicate_persistent_agent(&context.pool, &source, "Copy", None)
        .await
        .unwrap();
    let snapshot = db::get_latest_history_rowid(&context.pool, &source.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &context.pool,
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
    .unwrap();
    let promoted = db::materialize_persistent_fork(&context.pool, &fork, "Promoted")
        .await
        .unwrap();
    // The causal regression: source history rows carrying provenance disappear.
    context.compact(&source.id, 200_000, None).await.unwrap();
    let original_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM agent_history WHERE agent_id=? AND message_id=?")
            .bind(&source.id)
            .bind(&queued.id)
            .fetch_one(&context.pool)
            .await
            .unwrap();
    assert_eq!(original_rows, 0);
    for child in [&copied, &promoted] {
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_history WHERE agent_id=? AND message_id=?",
        )
        .bind(&child.id)
        .bind(&queued.id)
        .fetch_one(&context.pool)
        .await
        .unwrap();
        assert_eq!(linked, 1);
        create_test_message(&context.pool, &child.id, "replay copied history").await;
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
    use genai::chat::{MessageContent, ToolCall, ToolResponse};
    let (directory, server, _, mut context, agent) = fixture().await;
    context.context_config.compact_tail_tokens = 0;
    let original = format!("PRIVATE_OVERFLOW_BODY {}", "tool original ".repeat(20_000));
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::assistant(MessageContent::from_tool_calls(vec![ToolCall {
            call_id: "receipt_call".into(),
            fn_name: "bash".into(),
            fn_arguments: json!({"command":"true"}),
            thought_signatures: None,
        }])),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    db::append_history_message(
        &context.pool,
        &agent.id,
        &ChatMessage::from(ToolResponse::new("receipt_call", &original)),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let history = context.compact(&agent.id, 200_000, None).await.unwrap();
    let summary = serde_json::to_string(&history).unwrap();
    assert!(summary.contains("Compaction source archive"));
    let archives = std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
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
    db::append_history_message(
        &pool,
        &source.id,
        &ChatMessage::assistant("settled copied body"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    assert_eq!(
        db::get_pre_inflight_snapshot_rowid(&pool, &source.id)
            .await
            .unwrap(),
        Some(rowid - 1)
    );
    let copy = db::duplicate_persistent_agent(&pool, &source, "Copy pending source", None)
        .await
        .unwrap();
    let snapshot = db::get_latest_history_rowid(&pool, &source.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool,
        "Pending fork",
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
    .unwrap();
    let promoted = db::materialize_persistent_fork(&pool, &fork, "Promoted pending source")
        .await
        .unwrap();
    for child in [&copy, &promoted] {
        assert_eq!(
            db::get_pre_inflight_snapshot_rowid(&pool, &child.id)
                .await
                .unwrap(),
            db::get_latest_history_rowid(&pool, &child.id)
                .await
                .unwrap()
        );
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_history WHERE agent_id=? AND message_id=?",
        )
        .bind(&child.id)
        .bind(&queued.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            linked, 1,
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
        assert_eq!(
            db::get_pre_inflight_snapshot_rowid(&pool, &child.id)
                .await
                .unwrap(),
            Some(
                db::get_latest_history_rowid(&pool, &child.id)
                    .await
                    .unwrap()
                    .unwrap()
                    - 1
            )
        );
    }
}

struct DispatchTask(tokio::task::JoinHandle<()>);
impl Drop for DispatchTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn start_dispatcher(state: &saturn::api::AppState, client: genai::Client) -> DispatchTask {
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

async fn dispatch_fixture(
    limit: usize,
) -> (
    tempfile::TempDir,
    MockServer,
    axum::Router,
    saturn::api::AppState,
    genai::Client,
    db::Agent,
) {
    let (directory, server, _, context, _) = fixture().await;
    let mut config = crate::common::test_config();
    config.context.max_tokens = limit;
    config.context.compact_threshold = limit * 2 / 5;
    config.context.compact_tail_tokens = limit / 10;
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
    let (app, state) = crate::common::test_app_with_config_and_state(config).await;
    *state.tiers.write().unwrap() = (*context.resolved_tiers).clone();
    for provider in [
        saturn::provider_keys::ProviderName::OpenAI,
        saturn::provider_keys::ProviderName::Anthropic,
    ] {
        state
            .provider_keys
            .write()
            .unwrap()
            .set(provider, "hermetic-key".into());
    }
    let mut agent = create_test_agent(&state.pool, "Dispatch owner", None).await;
    sqlx::query("UPDATE agents SET model=? WHERE id=?")
        .bind("openai::gpt-4o")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    agent.model = Some("openai::gpt-4o".into());
    (directory, server, app, state, context.client, agent)
}

async fn wait_for_status(pool: &sqlx::SqlitePool, id: &str, status: db::AgentStatus) -> db::Agent {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let agent = db::get_agent(pool, id).await.unwrap().unwrap();
            if agent.status == status {
                return agent;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dispatcher must reach the requested status without redispatching forever")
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
    sqlx::query("UPDATE agents SET system_prompt=? WHERE id=?")
        .bind(&policy)
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let queued = create_test_message(
        &state.pool,
        &agent.id,
        "apply the normal standing instructions",
    )
    .await;
    let mut status_events = state.events.subscribe();
    let _dispatcher = start_dispatcher(&state, client);
    let acknowledged = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if db::get_message(&state.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    let mut executing = 0;
    let mut idle = 0;
    while let Ok(event) = status_events.try_recv() {
        if let saturn::events::SystemEvent::AgentStatusChanged { id, status } = event {
            if id == agent.id {
                executing += usize::from(status == "executing");
                idle += usize::from(status == "idle");
            }
        }
    }
    eprintln!("actual_dispatch_transitions executing={executing} idle={idle}");
    let requests = bodies(&server).await;
    eprintln!(
        "standing_bytes={} provider_requests={} acknowledged={} ready={}",
        policy.len(),
        requests.len(),
        acknowledged.is_ok(),
        db::list_ready_agents(&state.pool).await.unwrap().len()
    );
    assert!(
        acknowledged.is_ok(),
        "supported instructions must reach the provider and acknowledge the queued message"
    );
    assert_eq!(requests.len(), 1);
    let request: Value = serde_json::from_str(&requests[0]).unwrap();
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains(&policy));
    wait_for_status(&state.pool, &agent.id, db::AgentStatus::Idle).await;
}

#[tokio::test]
async fn dispatcher_halts_irreducible_context_once_and_retains_delivery() {
    let (_directory, server, app, state, client, agent) = dispatch_fixture(1_024).await;
    let cookie = crate::common::make_test_cookie(&app, "Tester")
        .await
        .unwrap();
    let queued = create_test_message(&state.pool, &agent.id, "retain this delivery").await;
    let mut events = state.events.subscribe();
    let _dispatcher = start_dispatcher(&state, client);
    let halted = wait_for_status(&state.pool, &agent.id, db::AgentStatus::Errored).await;
    assert!(halted
        .error_message
        .as_deref()
        .unwrap()
        .contains("Context ingress"));
    tokio::time::sleep(std::time::Duration::from_millis(180)).await;
    assert_eq!(
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::AgentStatus::Errored
    );
    assert!(
        !db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert!(db::list_ready_agents(&state.pool).await.unwrap().is_empty());
    assert!(bodies(&server).await.is_empty());
    let mut executions = 0;
    while let Ok(event) = events.try_recv() {
        if matches!(event, saturn::events::SystemEvent::AgentStatusChanged {id, status} if id==agent.id && status=="executing")
        {
            executions += 1;
        }
    }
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
    use tower::ServiceExt;
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/v1/agents/{}/retry", agent.id))
                .header("Cookie", cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    wait_for_delivery(&state.pool, &queued.id).await;
    assert_eq!(bodies(&server).await.len(), 1);
}

async fn wait_for_delivery(pool: &sqlx::SqlitePool, id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if db::get_message(pool, id).await.unwrap().unwrap().processed {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued delivery must finish without an autonomous retry loop");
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
    sqlx::query("UPDATE agents SET system_prompt=? WHERE id=?")
        .bind(&agent_policy)
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    // The fake provider reports no usable usage, so seed the Opus reading a
    // real first response would leave (cl100k-sized here). Uncalibrated, the
    // 2.0 default would put this ~220k standing policy over the 400k trigger.
    saturn::context::calibration::TokenRatio::default()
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
        sqlx::query("UPDATE agents SET model=? WHERE id=?")
            .bind(model)
            .bind(&agent.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let message =
            create_test_message(&state.pool, &agent.id, "apply all full standing policy").await;
        wait_for_delivery(&state.pool, &message.id).await;
        wait_for_status(&state.pool, &agent.id, db::AgentStatus::Idle).await;
    }
    let requests = bodies(&server).await;
    assert_eq!(
        requests.len(),
        2,
        "normal policy must not require compaction or retry"
    );
    // Calibrated, the standing policy fits the 400k trigger: no compaction.
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, saturn::events::SystemEvent::CompactionStarted { .. }),
            "unshrinkable standing context must not compact"
        );
    }
    for body in requests {
        let body: Value = serde_json::from_str(&body).unwrap();
        let policy = if let Some(text) = body["system"].as_str() {
            text.to_owned()
        } else if let Some(parts) = body["system"].as_array() {
            parts
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join("")
        } else if let Some(text) = body["messages"][0]["content"].as_str() {
            text.to_owned()
        } else {
            body["messages"][0]["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join("")
        };
        assert!(policy.contains(&global));
        assert!(policy.contains(&agent_policy));
        assert!(!policy.contains("Bounded custom instructions"));
    }
}

#[tokio::test]
async fn oversized_custom_policy_compacts_then_recovers_without_sharing_or_losing_settings() {
    for (workspace, max_tool_rounds) in [(true, 1), (false, 2)] {
        let (directory, server, _, mut context, mut agent) = fixture().await;
        context.tools_config.max_tool_rounds = max_tool_rounds;
        context.context_config.max_tokens = 100_000;
        context.context_config.compact_threshold = 40_000;
        context.context_config.compact_tail_tokens = 0;
        if !workspace {
            context.workspace_dir = None;
        }
        let original = format!(
            "CUSTOM_START\n{}\nCUSTOM_END",
            "Full operator-custom instructions retained here.\n".repeat(50000)
        );
        sqlx::query("UPDATE agents SET system_prompt=? WHERE id=?")
            .bind(&original)
            .bind(&agent.id)
            .execute(&context.pool)
            .await
            .unwrap();
        agent.system_prompt = Some(original.clone());
        let queued =
            create_test_message(&context.pool, &agent.id, "complete this retained delivery").await;
        execute(&context, &agent).await;
        let requests = bodies(&server).await;
        let parsed = requests
            .iter()
            .map(|body| serde_json::from_str::<Value>(body).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            parsed.iter().filter(|body| body["stream"] != true).count(),
            2,
            "existing compaction must run before truncating custom policy"
        );
        let request = parsed.iter().find(|body| body["stream"] == true).unwrap();
        assert!(format!("{:?}",db::get_history_messages(&context.pool,&agent.id).await.unwrap()).contains("Acknowledged."),"internal recovery must not consume the actual provider/tool-round allowance and acknowledge unanswered work");
        let policy = request["messages"][0]["content"].as_str().unwrap();
        assert!(policy.contains("CUSTOM_START"));
        assert!(!policy.contains("CUSTOM_END"));
        assert!(requests.iter().all(|body| body.len() < 1024 * 1024));
        assert!(saturn::context::count_tokens(&request.to_string()) < 100_000);
        assert_eq!(
            db::get_agent(&context.pool, &agent.id)
                .await
                .unwrap()
                .unwrap()
                .system_prompt
                .as_deref(),
            Some(original.as_str())
        );
        assert!(
            db::get_message(&context.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let uploads = std::fs::read_dir(directory.path().join("uploads"))
            .unwrap()
            .collect::<Vec<_>>();
        if workspace {
            assert!(policy.contains(&hex::encode(Sha256::digest(original.as_bytes()))));
            assert!(std::fs::read_dir(directory.path().join("owner"))
                .unwrap()
                .any(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap() == original));
        } else {
            assert!(policy.contains("full original retained in agent settings; not a file pointer"));
            assert!(
                !uploads.iter().any(|entry| std::fs::read_to_string(
                    entry.as_ref().unwrap().path()
                )
                .unwrap()
                    == original),
                "private custom instructions must not be shared via uploads"
            );
        }
    }
}

#[tokio::test]
async fn compaction_archive_failure_halts_once_and_retry_keeps_history_intact() {
    use axum::{
        body::Body,
        http::{Request as HttpRequest, StatusCode},
    };
    use tower::ServiceExt;
    let (directory, server, app, state, client, agent) = dispatch_fixture(100_000).await;
    let cookie = crate::common::make_test_cookie(&app, "Tester")
        .await
        .unwrap();
    let root = directory.path().join("missing-private-root");
    let mut context = super::redispatch_skip::executor_for(
        state.pool.clone(),
        format!("{}/", server.uri()),
        "openai::gpt-4o",
    );
    context.provider_keys = state.provider_keys.clone();
    context.workspace_dir = Some(root.clone());
    context.uploads_dir = state.config.uploads.dir.clone();
    context.context_config.max_tokens = 100_000;
    context.context_config.compact_threshold = 1_000;
    context.context_config.compact_tail_tokens = 0;
    context.client = client;
    for _ in 0..8 {
        db::append_history_message(
            &state.pool,
            &agent.id,
            &ChatMessage::user("previous context ".repeat(900)),
            None,
            Some("user:u:Tester"),
        )
        .await
        .unwrap();
    }
    let before = history_rows(&state.pool, &agent.id).await;
    let queued = create_test_message(&state.pool, &agent.id, "unfinished new work").await;
    sqlx::query("UPDATE agents SET status='executing' WHERE id=?")
        .bind(&agent.id)
        .execute(&state.pool)
        .await
        .unwrap();
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    let error = context.execute(agent.clone(), receiver).await.unwrap_err();
    assert!(matches!(
        error,
        saturn::executor::ExecutorError::Compaction(saturn::context::CompactionError::Ingress(_))
    ));
    saturn::dispatcher::finalize_terminal_outcome_with_binding(
        &state.pool,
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
    let halted = wait_for_status(&state.pool, &agent.id, db::AgentStatus::Errored).await;
    let error = halted.error_message.as_deref().unwrap();
    assert!(error.contains("Context ingress:"), "{error}");
    assert!(!error.contains(saturn::dispatcher::COMPACTION_HALT_MESSAGE));
    assert!(
        !db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert_eq!(history_rows(&state.pool, &agent.id).await, before);
    assert!(bodies(&server).await.is_empty());
    let response = app
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri(format!("/api/v1/agents/{}/retry", agent.id))
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        db::AgentStatus::Idle
    );
    assert_eq!(
        history_rows(&state.pool, &agent.id).await,
        before,
        "retry of storage errors must not use the destructive compaction escape hatch"
    );
    assert!(
        !db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    std::fs::create_dir(&root).unwrap();
    execute(
        &context,
        &db::get_agent(&state.pool, &agent.id)
            .await
            .unwrap()
            .unwrap(),
    )
    .await;
    assert!(
        db::get_message(&state.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

async fn history_rows(pool: &sqlx::SqlitePool, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT message_json FROM agent_history WHERE agent_id=? ORDER BY seq")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn smaller_model_budget_recovers_custom_policy_after_history_compaction() {
    let (_directory, server, _, mut context, mut agent) = fixture().await;
    let policy = format!(
        "SMALLER_POLICY_START\n{}\nSMALLER_POLICY_END",
        " xzy !".repeat(16000)
    );
    agent.system_prompt = Some(policy.clone());
    sqlx::query("UPDATE agents SET system_prompt=? WHERE id=?")
        .bind(&policy)
        .bind(&agent.id)
        .execute(&context.pool)
        .await
        .unwrap();
    context.context_config.max_tokens = 200_000;
    context.context_config.compact_threshold = 100_000;
    context.context_config.compact_tail_tokens = 0;
    create_test_message(&context.pool, &agent.id, "initial normal model context").await;
    execute(&context, &agent).await;
    let before = bodies(&server).await;
    assert!(
        serde_json::from_str::<Value>(&before[0]).unwrap()["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(&policy)
    );
    context.model = Arc::new("openai::gpt-6.1-sol".into());
    context.context_config.max_tokens = 24_000;
    context.context_config.compact_threshold = 9_600;
    let queued = create_test_message(
        &context.pool,
        &agent.id,
        "same retained work after smaller selection",
    )
    .await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    let final_body: Value = serde_json::from_str(requests.last().unwrap()).unwrap();
    // Post-turn compaction may follow the normal answer, so pick its stream.
    let final_body = requests
        .iter()
        .rev()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .find(|body| body["stream"] == true)
        .unwrap_or(final_body);
    let prompt = final_body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("SMALLER_POLICY_START"));
    assert!(!prompt.contains("SMALLER_POLICY_END"));
    assert!(prompt.contains("Bounded context excerpt"));
    assert!(saturn::context::count_tokens(&final_body.to_string()) < 24_000);
    assert!(
        db::get_message(&context.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert_eq!(
        db::get_agent(&context.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some(policy.as_str())
    );
    assert!(
        requests[before.len()..]
            .iter()
            .any(|body| serde_json::from_str::<Value>(body).unwrap()["stream"] != true),
        "history compaction precedes bounded custom projection"
    );
}

#[tokio::test]
async fn retained_history_pressure_after_compaction_uses_bounded_provider_projection() {
    let (directory, server, _, mut context, agent) = fixture().await;
    context.context_config.max_tokens = 24_000;
    context.context_config.compact_threshold = 9_600;
    context.context_config.compact_tail_tokens = 20_000;
    for turn in 0..25 {
        let text = format!("history-{turn}: {}", "xzy ! ".repeat(1000));
        let message = if turn % 2 == 0 {
            ChatMessage::user(text)
        } else {
            ChatMessage::assistant(text)
        };
        db::append_history_message(
            &context.pool,
            &agent.id,
            &message,
            None,
            Some("user:u:Tester"),
        )
        .await
        .unwrap();
    }
    let queued = create_test_message(
        &context.pool,
        &agent.id,
        "RETAINED_LATEST_WORK_AFTER_COMPACTION",
    )
    .await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    let normal = requests
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .find(|body| body["stream"] == true)
        .unwrap();
    let serialized = normal.to_string();
    assert!(
        serialized.contains("Bounded historical context after compaction"),
        "{serialized}"
    );
    assert!(serialized.contains("RETAINED_LATEST_WORK_AFTER_COMPACTION"));
    assert!(serialized.len() < 1024 * 1024);
    assert!(saturn::context::count_tokens(&serialized) < 24_000);
    assert!(
        db::get_message(&context.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert!(std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .any(|entry| std::fs::read_to_string(entry.unwrap().path())
            .unwrap()
            .contains("RETAINED_LATEST_WORK_AFTER_COMPACTION")));
}

#[tokio::test]
async fn trusted_custom_past_eight_mib_safety_ceiling_recovers_with_private_original() {
    let (directory, server, _, mut context, mut agent) = fixture().await;
    context.context_config.max_tokens = 4_000_000;
    context.context_config.compact_threshold = 1_600_000;
    context.context_config.compact_tail_tokens = 0;
    let policy = format!(
        "HARD_CEILING_START\n{}\nHARD_CEILING_END",
        "trusted custom ".repeat(650_000)
    );
    assert!(policy.len() > 8 * 1024 * 1024);
    agent.system_prompt = Some(policy.clone());
    sqlx::query("UPDATE agents SET system_prompt=? WHERE id=?")
        .bind(&policy)
        .bind(&agent.id)
        .execute(&context.pool)
        .await
        .unwrap();
    let queued = create_test_message(
        &context.pool,
        &agent.id,
        "retain this work under the finite application safety ceiling",
    )
    .await;
    execute(&context, &agent).await;
    let requests = bodies(&server).await;
    let normal = requests
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .find(|body| body["stream"] == true)
        .unwrap();
    let prompt = normal["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("HARD_CEILING_START"));
    assert!(!prompt.contains("HARD_CEILING_END"));
    assert!(prompt.contains("Bounded context excerpt"));
    assert!(prompt.contains(&hex::encode(Sha256::digest(policy.as_bytes()))));
    assert!(normal.to_string().len() < 8 * 1024 * 1024);
    assert!(
        db::get_message(&context.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    assert!(std::fs::read_dir(directory.path().join("owner"))
        .unwrap()
        .any(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap() == policy));
    assert_eq!(
        db::get_agent(&context.pool, &agent.id)
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some(policy.as_str())
    );
}

#[tokio::test]
async fn many_small_history_parts_recover_before_tokenization_or_aggregate_rejection() {
    for (rows, repetitions) in [(12_000, 3), (5_000, 11)] {
        let (directory, server, _, mut context, agent) = fixture().await;
        context.context_config.max_tokens = 100_000;
        context.context_config.compact_threshold = 40_000;
        context.context_config.compact_tail_tokens = 10_000;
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
        let requests = bodies(&server).await;
        assert!(
            requests
                .iter()
                .any(|body| serde_json::from_str::<Value>(body).unwrap()["stream"] != true),
            "aggregate pressure must go through bounded compaction"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|body| serde_json::from_str::<Value>(body).unwrap()["stream"] == true)
                .count(),
            1
        );
        assert!(requests.iter().all(|body| body.len() < 1024 * 1024));
        assert!(requests
            .iter()
            .any(|body| body.contains("LATEST_MANY_SMALL_PARTS_WORK")));
        assert!(
            db::get_message(&context.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        assert!(
            std::fs::read_dir(directory.path().join("owner"))
                .unwrap()
                .any(|entry| {
                    let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
                    text.contains("ROW-00000") && text.contains(&format!("ROW-{:05}", rows - 1))
                }),
            "full authorized aggregate must remain retrievable, not silently dropped"
        );
    }
}

#[tokio::test]
async fn unusable_summaries_preserve_work_until_a_later_successful_attempt() {
    for truncated in [false, true] {
        let (directory, server, provider, mut context, agent) = fixture().await;
        context.context_config.max_tokens = 100_000;
        context.context_config.compact_threshold = 1_000;
        context.context_config.compact_tail_tokens = 0;
        context.tools_config.max_tool_rounds = 1;
        *provider.1.lock().unwrap() = Some(if truncated {
            "unusable partial summary".into()
        } else {
            String::new()
        });
        if truncated {
            *provider.2.lock().unwrap() = Some("length".into());
        }
        let original = format!(
            "ORIGINAL_BEFORE_FAILED_SUMMARY\n{}",
            "earlier retained work ".repeat(1200)
        );
        db::append_history_message(
            &context.pool,
            &agent.id,
            &ChatMessage::user(&original),
            None,
            Some("user:u:Tester"),
        )
        .await
        .unwrap();
        let before = history_rows(&context.pool, &agent.id).await;
        let queued = create_test_message(
            &context.pool,
            &agent.id,
            "CURRENT_WORK_REQUIRES_REAL_ANSWER",
        )
        .await;
        let (_sender, receiver) = tokio::sync::watch::channel(None);
        let error = context.execute(agent.clone(), receiver).await.unwrap_err();
        assert!(
            match truncated {
                true => matches!(
                    error,
                    saturn::executor::ExecutorError::Compaction(
                        saturn::context::CompactionError::Truncated { .. }
                    )
                ),
                false => matches!(
                    error,
                    saturn::executor::ExecutorError::Compaction(
                        saturn::context::CompactionError::NoSummary
                    )
                ),
            },
            "{error:?}"
        );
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
        assert!(
            !db::get_message(&context.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let failed_history = history_rows(&context.pool, &agent.id).await;
        assert!(
            failed_history.starts_with(&before),
            "exhaustion must preserve authoritative history"
        );
        assert!(!failed_history
            .iter()
            .any(|row| row.contains("Acknowledged.")));
        // A later explicit execution gets a fresh budget only after the
        // operator/provider has repaired the cause; no unasked normal fallback.
        *provider.1.lock().unwrap() =
            Some("Summary retained. CURRENT_WORK_REQUIRES_REAL_ANSWER.".into());
        *provider.2.lock().unwrap() = None;
        execute(&context, &agent).await;
        let requests = bodies(&server).await;
        let parsed = requests
            .iter()
            .map(|body| serde_json::from_str::<Value>(body).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            parsed.iter().filter(|body| body["stream"] == true).count(),
            1
        );
        let normal = parsed.iter().find(|body| body["stream"] == true).unwrap();
        assert!(normal
            .to_string()
            .contains("CURRENT_WORK_REQUIRES_REAL_ANSWER"));
        assert!(saturn::context::count_tokens(&normal.to_string()) < 100_000);
        assert!(normal.to_string().len() < 1024 * 1024);
        assert!(
            db::get_message(&context.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let after = history_rows(&context.pool, &agent.id).await;
        assert!(
            after.iter().any(|row| row.contains("COMPACTED HISTORY")),
            "only the later successful summary may replace source rows"
        );
        assert!(
            after.iter().any(|row| row.contains("Acknowledged.")),
            "only the actual provider answer justifies ACK"
        );
        assert!(!after.iter().any(|row| row.contains("Turn ended early:")));
        assert!(std::fs::read_dir(directory.path().join("owner"))
            .unwrap()
            .any(|entry| std::fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .contains("ORIGINAL_BEFORE_FAILED_SUMMARY")));
    }
}

#[tokio::test]
async fn compaction_noncapacity_failures_never_trigger_destructive_retry_or_ack() {
    use axum::{body::Body, http::Request as HttpRequest};
    use tower::ServiceExt;
    for failure in ["provider_auth", "provider_refusal", "database_commit"] {
        let (directory, server, app, state, client, mut agent) = dispatch_fixture(100_000).await;
        let cookie = crate::common::make_test_cookie(&app, "Tester")
            .await
            .unwrap();
        let provider = Provider::default();
        server.reset().await;
        if failure == "provider_refusal" {
            *provider.2.lock().unwrap() = Some("refusal".into());
            *provider.1.lock().unwrap() = Some(String::new());
            agent.model = Some("anthropic::claude-opus-5-5".into());
            sqlx::query("UPDATE agents SET model=? WHERE id=?")
                .bind(&agent.model)
                .bind(&agent.id)
                .execute(&state.pool)
                .await
                .unwrap();
        } else if failure == "provider_auth" {
            *provider.3.lock().unwrap() = Some(401);
        }
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(provider.clone())
            .mount(&server)
            .await;
        let root = directory.path().join("provider-owner");
        std::fs::create_dir(&root).unwrap();
        let mut context = super::redispatch_skip::executor_for(
            state.pool.clone(),
            format!("{}/", server.uri()),
            agent.model.as_deref().unwrap(),
        );
        context.provider_keys = state.provider_keys.clone();
        context.workspace_dir = Some(root);
        context.uploads_dir = state.config.uploads.dir.clone();
        context.context_config.max_tokens = 100_000;
        context.context_config.compact_threshold = 1_000;
        context.context_config.compact_tail_tokens = 0;
        context.client = client;
        for _ in 0..8 {
            db::append_history_message(
                &state.pool,
                &agent.id,
                &ChatMessage::user("retained source for provider recovery ".repeat(500)),
                None,
                Some("user:u:Tester"),
            )
            .await
            .unwrap();
        }
        let before = history_rows(&state.pool, &agent.id).await;
        if failure == "database_commit" {
            sqlx::query("CREATE TRIGGER reject_compaction_delete BEFORE DELETE ON agent_history BEGIN SELECT RAISE(ABORT,'synthetic compaction storage failure'); END;").execute(&state.pool).await.unwrap();
        }
        let queued =
            create_test_message(&state.pool, &agent.id, "unfinished provider-error work").await;
        sqlx::query("UPDATE agents SET status='executing' WHERE id=?")
            .bind(&agent.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let (_sender, receiver) = tokio::sync::watch::channel(None);
        let error = context.execute(agent.clone(), receiver).await.unwrap_err();
        assert!(
            match failure {
                "provider_refusal" => matches!(
                    error,
                    saturn::executor::ExecutorError::Compaction(
                        saturn::context::CompactionError::Refusal { .. }
                    )
                ),
                "provider_auth" => matches!(
                    error,
                    saturn::executor::ExecutorError::Compaction(
                        saturn::context::CompactionError::Llm(_)
                    )
                ),
                _ => matches!(
                    error,
                    saturn::executor::ExecutorError::Compaction(
                        saturn::context::CompactionError::Database(_)
                    )
                ),
            },
            "expected {failure}, got {error:?}"
        );
        saturn::dispatcher::finalize_terminal_outcome_with_binding(
            &state.pool,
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
        let halted = wait_for_status(&state.pool, &agent.id, db::AgentStatus::Errored).await;
        assert!(
            !halted
                .error_message
                .as_deref()
                .unwrap()
                .contains(saturn::dispatcher::COMPACTION_HALT_MESSAGE),
            "provider failure is not history loss repair: {:?}",
            halted.error_message
        );
        assert!(db::list_ready_agents(&state.pool)
            .await
            .unwrap()
            .iter()
            .all(|ready| ready.agent.id != agent.id));
        assert!(
            !db::get_message(&state.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        let after_failure = history_rows(&state.pool, &agent.id).await;
        assert!(
            after_failure.starts_with(&before),
            "{failure}: failed compaction may not delete or rewrite any original source row"
        );
        let notices = &after_failure[before.len()..];
        assert_eq!(notices.len(), usize::from(failure != "database_commit"));
        for row in notices {
            let notice: ChatMessage = serde_json::from_str(row).unwrap();
            assert_eq!(notice.role, genai::chat::ChatRole::System);
            assert!(notice
                .content
                .first_text()
                .unwrap()
                .contains("Provider error:"));
            assert!(notice.content.first_text().unwrap().contains("Retrying"));
        }
        let requests = bodies(&server).await;
        // Safe provider calls get exactly three extra attempts. An uncertain
        // commit gets no whole-compaction replay and no normal-turn fallback.
        assert_eq!(
            requests.len(),
            if failure == "database_commit" { 1 } else { 4 }
        );
        if failure != "database_commit" {
            assert!(requests.iter().all(|body| body == &requests[0]));
        }
        assert!(requests
            .iter()
            .all(|body| serde_json::from_str::<Value>(body).unwrap()["stream"] != true));
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(format!("/api/v1/agents/{}/retry", agent.id))
                    .header("Cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["history_rows_dropped"], 0);
        assert_eq!(
            history_rows(&state.pool, &agent.id).await,
            after_failure,
            "provider outage/refusal retry must not delete source history"
        );
        assert!(
            !db::get_message(&state.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed
        );
        if failure == "database_commit" {
            sqlx::query("DROP TRIGGER reject_compaction_delete")
                .execute(&state.pool)
                .await
                .unwrap();
        }
        *provider.1.lock().unwrap() = None;
        *provider.2.lock().unwrap() = None;
        *provider.3.lock().unwrap() = None;
        execute(
            &context,
            &db::get_agent(&state.pool, &agent.id)
                .await
                .unwrap()
                .unwrap(),
        )
        .await;
        assert!(
            db::get_message(&state.pool, &queued.id)
                .await
                .unwrap()
                .unwrap()
                .processed,
            "after explicit retry and provider repair, the retained delivery must answer"
        );
        assert!(history_rows(&state.pool, &agent.id)
            .await
            .iter()
            .any(|row| row.contains("Acknowledged.")));
    }
}

/// Anthropic stand-in for long signed-thinking tool loops: scripted streamed
/// rounds, then a plain answer; non-streamed requests are summaries.
#[derive(Clone, Default)]
struct SignedLoop {
    rounds: Arc<Mutex<VecDeque<String>>>,
    summaries: Arc<Mutex<usize>>,
}

impl Respond for SignedLoop {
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
        let round = self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| {
            super::reasoning_continuity::anthropic(&[json!({"type":"text", "text":"LOOP_DONE"})])
        });
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(round)
    }
}

/// Runs one Claude turn of `rounds` signed-thinking tool calls and asserts it
/// completes through real compactions (never the last-resort projection).
/// Returns the number of summaries the turn needed.
async fn signed_loop_completes(
    max_tokens: usize,
    compact_threshold: usize,
    rounds: usize,
    thinking_repeat: usize,
    text_blocks: usize,
) -> usize {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("uploads")).unwrap();
    std::fs::create_dir(directory.path().join("owner")).unwrap();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Owner", None).await;
    let server = MockServer::start().await;
    let provider = SignedLoop::default();
    let thinking = "weigh the next orchestration step carefully. ".repeat(thinking_repeat);
    // Each visible text part stays under the per-part ingress bound.
    let text = "record the orchestration outcome for the owner. ".repeat(100);
    for round in 0..rounds {
        let mut blocks = vec![
            json!({"type":"thinking", "thinking":format!("{round}: {thinking}"), "signature":format!("signature-{round}")}),
        ];
        blocks.extend(
            (0..text_blocks)
                .map(|part| json!({"type":"text", "text":format!("{round}.{part}: {text}")})),
        );
        blocks.push(json!({"type":"tool_use", "id":format!("toolu_{round}"), "name":"search_agents", "input":{"query":"continuity"}}));
        provider
            .rounds
            .lock()
            .unwrap()
            .push_back(super::reasoning_continuity::anthropic(&blocks));
    }
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(provider.clone())
        .mount(&server)
        .await;
    let mut context =
        super::redispatch_skip::executor_for(pool, format!("{}/", server.uri()), "claude-opus-4-8");
    context.reasoning_effort = Arc::new("high".into());
    context.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "hermetic-key".into(),
    );
    context.uploads_dir = directory.path().join("uploads").to_str().unwrap().into();
    context.workspace_dir = Some(directory.path().join("owner"));
    context.skills_config.enabled = false;
    context.context_config.max_tokens = max_tokens;
    context.context_config.compact_threshold = compact_threshold;
    context.context_config.compact_tail_tokens = 2_000;
    let queued = create_test_message(&context.pool, &agent.id, "LONG_SIGNED_LOOP").await;
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context
        .execute(agent.clone(), receiver)
        .await
        .expect("an over-budget signed-thinking turn must compact, not halt");
    assert!(provider.rounds.lock().unwrap().is_empty());
    assert!(!bodies(&server)
        .await
        .iter()
        .any(|body| body.contains("Bounded historical context")));
    let history = db::get_history_messages(&context.pool, &agent.id)
        .await
        .unwrap();
    assert!(serde_json::to_string(&history)
        .unwrap()
        .contains("LOOP_DONE"));
    assert!(
        db::get_message(&context.pool, &queued.id)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    let summaries = *provider.summaries.lock().unwrap();
    summaries
}

#[tokio::test]
async fn long_signed_thinking_turn_compacts_repeatedly_instead_of_halting() {
    // Reported halt: a Claude turn with signed thinking crossed the threshold
    // a third time; the per-turn compaction cap skipped compaction and the
    // last-resort projection refused signed history, halting the agent with
    // "request exceeds selected model input budget". Production default
    // shape: threshold == input budget (40k window - 20k reservation).
    assert!(signed_loop_completes(40_000, 20_000, 24, 500, 0).await >= 3);
}

#[tokio::test]
async fn compaction_runs_before_a_threshold_above_the_input_budget() {
    // A threshold above the input budget (window minus output reservation)
    // left a band where every request was rejected before compaction was
    // tried. The budget caps the trigger instead.
    // 26k window, 30k threshold: the reservation floors at 1,024, leaving a
    // 24,976-token budget the old trigger could never reach.
    // Growth is replayed visible text, so the request itself crosses it.
    assert!(signed_loop_completes(26_000, 30_000, 16, 1, 3).await >= 1);
}

#[derive(Clone)]
struct UsageLoop {
    rounds: Arc<Mutex<VecDeque<String>>>,
    summaries: Arc<Mutex<usize>>,
    usage: Option<(usize, usize)>,
}

impl Respond for UsageLoop {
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
        let mut round = self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| {
            super::reasoning_continuity::anthropic(&[json!({"type":"text", "text":"LOOP_DONE"})])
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

async fn assert_usage_loop_completed<T>(
    context: &ExecutorContext,
    agent: &str,
    message: &str,
    remaining: &Mutex<VecDeque<T>>,
) {
    assert!(remaining.lock().unwrap().is_empty());
    let history = db::get_history_messages(&context.pool, agent)
        .await
        .unwrap();
    assert!(serde_json::to_string(&history)
        .unwrap()
        .contains("LOOP_DONE"));
    assert!(
        db::get_message(&context.pool, message)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
}

/// One Claude turn of ten growing tool rounds on a 400k window with
/// `threshold`, starting from `start_ratio`; returns the summaries it needed
/// and the ratio it ended with.
async fn usage_loop(
    threshold: usize,
    usage: Option<(usize, usize)>,
    start_ratio: f64,
) -> (usize, f64) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("uploads")).unwrap();
    std::fs::create_dir(directory.path().join("owner")).unwrap();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Owner", None).await;
    let server = MockServer::start().await;
    let provider = UsageLoop {
        rounds: Default::default(),
        summaries: Default::default(),
        usage,
    };
    let text = "record the orchestration outcome for the owner. ".repeat(100);
    for round in 0..10 {
        provider.rounds.lock().unwrap().push_back(super::reasoning_continuity::anthropic(&[
            json!({"type":"text", "text":format!("{round}.0: {text}")}),
            json!({"type":"text", "text":format!("{round}.1: {text}")}),
            json!({"type":"tool_use", "id":format!("toolu_{round}"), "name":"search_agents", "input":{"query":"continuity"}}),
        ]));
    }
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(provider.clone())
        .mount(&server)
        .await;
    let mut context =
        super::redispatch_skip::executor_for(pool, format!("{}/", server.uri()), "claude-opus-4-8");
    context.provider_keys.write().unwrap().set(
        saturn::provider_keys::ProviderName::Anthropic,
        "hermetic-key".into(),
    );
    context.uploads_dir = directory.path().join("uploads").to_str().unwrap().into();
    context.workspace_dir = Some(directory.path().join("owner"));
    context.skills_config.enabled = false;
    context.context_config.max_tokens = 400_000;
    context.context_config.compact_threshold = threshold;
    context.context_config.compact_tail_tokens = 2_000;
    context.token_ratio = saturn::context::calibration::TokenRatio::new(start_ratio);
    let queued = create_test_message(&context.pool, &agent.id, "USAGE_LOOP").await;
    let ratio = context.token_ratio.clone();
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context
        .execute(agent.clone(), receiver)
        .await
        .expect("the usage loop completes");
    let bodies = bodies(&server).await;
    assert_usage_loop_completed(&context, &agent.id, &queued.id, &provider.rounds).await;
    if *provider.summaries.lock().unwrap() == 0 {
        assert!(bodies.iter().any(|body| body.contains("toolu_9")));
    }
    let summaries = *provider.summaries.lock().unwrap();
    (summaries, ratio.get())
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

/// OpenAI-protocol twin of [`UsageLoop`] (OpenRouter and other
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
        let chunk = |choices: Value| json!({"id":"usage-loop", "object":"chat.completion.chunk", "created":0, "model":model, "choices":choices});
        let frame = |delta: Value, reason: Option<&str>| {
            chunk(json!([{"index":0, "delta":delta, "finish_reason":reason}]))
        };
        let text = "record the orchestration outcome for the owner. ".repeat(100);
        let mut frames = match self.rounds.lock().unwrap().pop_front() {
            Some(round) => vec![
                frame(
                    json!({"role":"assistant", "content":format!("{round}.0: {text}\n{round}.1: {text}")}),
                    None,
                ),
                frame(
                    json!({"tool_calls":[{"index":0, "id":format!("call_{round}"), "type":"function", "function":{"name":"search_agents", "arguments":"{\"query\":\"continuity\"}"}}]}),
                    None,
                ),
                frame(json!({}), Some("tool_calls")),
            ],
            None => vec![
                frame(json!({"role":"assistant", "content":"LOOP_DONE"}), None),
                frame(json!({}), Some("stop")),
            ],
        };
        if let (true, Some((numerator, denominator))) = (asked, self.usage) {
            let reported = request.body.len() * numerator / denominator;
            let mut usage = chunk(json!([]));
            usage["usage"] = json!({"prompt_tokens":reported, "completion_tokens":1, "total_tokens":reported + 1});
            frames.push(usage);
        }
        let stream = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect::<String>();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("{stream}data: [DONE]\n\n"))
    }
}

/// One OpenAI-protocol turn of ten growing tool rounds on a 400k window with
/// `threshold`, starting from `start_ratio` (`None`: the agent's default for
/// `model`); returns the summaries it needed, the ratio it ended with, and how
/// many streamed requests asked for usage.
async fn openai_usage_loop(
    model: &str,
    key: Option<saturn::provider_keys::ProviderName>,
    threshold: usize,
    usage: Option<(usize, usize)>,
    start_ratio: Option<f64>,
) -> (usize, f64, usize) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("uploads")).unwrap();
    std::fs::create_dir(directory.path().join("owner")).unwrap();
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "Owner", None).await;
    let server = MockServer::start().await;
    let provider = OpenAiUsageLoop {
        usage,
        ..Default::default()
    };
    provider.rounds.lock().unwrap().extend(0..10);
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(provider.clone())
        .mount(&server)
        .await;
    let mut context =
        super::redispatch_skip::executor_for(pool, format!("{}/", server.uri()), model);
    if let Some(key) = key {
        context
            .provider_keys
            .write()
            .unwrap()
            .set(key, "hermetic-key".into());
    }
    context.uploads_dir = directory.path().join("uploads").to_str().unwrap().into();
    context.workspace_dir = Some(directory.path().join("owner"));
    context.skills_config.enabled = false;
    context.context_config.max_tokens = 400_000;
    context.context_config.compact_threshold = threshold;
    context.context_config.compact_tail_tokens = 2_000;
    context.token_ratio = match start_ratio {
        Some(ratio) => saturn::context::calibration::TokenRatio::new(ratio),
        None => saturn::context::calibration::TokenRatio::for_agent(&agent.id, model),
    };
    let queued = create_test_message(&context.pool, &agent.id, "USAGE_LOOP").await;
    let ratio = context.token_ratio.clone();
    let (_sender, receiver) = tokio::sync::watch::channel(None);
    context
        .execute(agent.clone(), receiver)
        .await
        .expect("the usage loop completes");
    let bodies = bodies(&server).await;
    assert_usage_loop_completed(&context, &agent.id, &queued.id, &provider.rounds).await;
    if *provider.summaries.lock().unwrap() == 0 {
        assert!(bodies.iter().any(|body| body.contains("call_9")));
    }
    let summaries = *provider.summaries.lock().unwrap();
    let usage_requests = *provider.usage_requests.lock().unwrap();
    (summaries, ratio.get(), usage_requests)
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
    let key = Some(saturn::provider_keys::ProviderName::OpenAI);
    let (summaries, ratio, _) = openai_usage_loop("openai::gpt-4o", key, 25_000, None, None).await;
    assert_eq!(ratio, 1.0);
    assert!(summaries >= 1);
    let (summaries, ratio, asked) =
        openai_usage_loop("openai::gpt-4o", key, 25_000, Some((1, 8)), None).await;
    assert!(asked > 0, "usage must be requested");
    assert_eq!(summaries, 0);
    assert!(ratio < 1.0, "{ratio}");
}
