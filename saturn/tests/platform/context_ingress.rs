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
);

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap();
        if body["stream"] != true {
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"summary", "object":"chat.completion", "model":model,
                "choices":[{"index":0,"message":{"role":"assistant","content":self.1.lock().unwrap().clone().unwrap_or_else(|| "Summary retained.".into())},"finish_reason":"stop"}],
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
