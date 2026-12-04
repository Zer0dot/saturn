use super::super::setup::BatchItem;
use super::super::ExecutorContext;
use crate::db::{self, MessageSender};
use genai::chat::{ChatMessage, ContentPart};
use std::sync::Arc;

const NOTE: &str = "Your background processes still running";

fn executor(pool: sqlx::SqlitePool) -> ExecutorContext {
    let config = crate::Config::default();
    ExecutorContext {
        pool: pool.clone(),
        model: Arc::new("test".into()),
        reasoning_effort: Arc::new("off".into()),
        tools_config: config.tools.clone(),
        workspace_config: Default::default(),
        mcp_config: config.mcp.clone(),
        limits_config: config.limits.clone(),
        skills_config: config.skills.clone(),
        api_config: config.api.clone(),
        context_config: config.context.clone(),
        max_output_tokens: None,
        max_output_override: None,
        uploads_dir: config.uploads.dir.clone(),
        events: tokio::sync::broadcast::channel(64).0,
        sandbox: Default::default(),
        protected_paths: Default::default(),
        client: genai::Client::new().expect("genai client builds"),
        resolved_tiers: Arc::new(config.resolve_tiers().unwrap()),
        workspace_dir: None,
        shared_dir: None,
        credential_key: Arc::new(crate::credentials::CredentialKey::from_secret(
            "disposable-test-key-00000000000000000000000",
        )),
        mcp: crate::mcp::McpSupervisor::new(pool, Default::default()),
        demos: Default::default(),
        interrupt_map: Default::default(),
        provider_keys: Arc::new(std::sync::RwLock::new(
            crate::provider_keys::ProviderKeys::empty(),
        )),
        models_overrides: Default::default(),
        model_context: Default::default(),
        discovered_models: Default::default(),
        scout_tracker: crate::skills::scout::new_tracker(),
        skills_prompt_cache: crate::skills::prompt_cache::new_cache(),
        sync_parked: crate::skills::sync_wait::new_parked(),
        watcher_runtime: crate::watcher::WatcherRuntime::new(),
        github_config: config.github.clone(),
        github_token_cache: crate::github_app::GithubTokenCache::new(),
        token_ratio: Default::default(),
        selfhost_native: false,
        config: Arc::new(config),
    }
}

struct Sleeper(std::process::Child);
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn texts(messages: &[ChatMessage]) -> String {
    format!("{messages:?}")
}

async fn turn(
    executor: &ExecutorContext,
    agent: &db::Agent,
    payload: &str,
) -> (Vec<ChatMessage>, String) {
    let message = db::create_message(
        &executor.pool,
        &MessageSender::User("u1".into()),
        &agent.id,
        db::MessageType::Standard,
        db::Urgency::Normal,
        None,
        payload,
        None,
        None,
    )
    .await
    .unwrap();
    let batch = vec![BatchItem {
        message,
        user_parts: vec![ContentPart::from_text(payload)],
        from_label: "user:u1:Ada".into(),
    }];
    let history = db::get_history_messages(&executor.pool, &agent.id)
        .await
        .unwrap();
    let mut events = executor.events.subscribe();
    let (_tx, mut rx) = tokio::sync::watch::channel(None);
    let (messages, appended, _) = executor
        .build_message_history(
            agent,
            &batch,
            history,
            &super::super::github_auth::GithubAccess::Unavailable,
            &mut Default::default(),
            &mut rx,
        )
        .await
        .unwrap();
    assert_eq!(appended, 1);
    let mut emitted = String::new();
    while let Ok(event) = events.try_recv() {
        emitted.push_str(&format!("{event:?}"));
    }
    (messages, emitted)
}

async fn reply(pool: &sqlx::SqlitePool, agent: &db::Agent) {
    db::append_history_message(pool, &agent.id, &ChatMessage::assistant("ok"), None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn note_is_a_runtime_row_written_on_change_and_keeps_the_prefix_stable() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let agent = db::create_agent(&pool, "Bg", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let executor = executor(pool.clone());

    let (quiet, _) = turn(&executor, &agent, "first").await;
    assert!(!texts(&quiet).contains(NOTE));
    reply(&pool, &agent).await;

    let marker = crate::agent_processes::marker(&pool, &agent.id)
        .await
        .unwrap();
    let mut sleeper = Sleeper(
        std::process::Command::new("sleep")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .arg("300")
            .env(crate::agent_processes::OWNER_ENV, marker)
            .spawn()
            .unwrap(),
    );
    let (busy, emitted) = turn(&executor, &agent, "second").await;
    let request = texts(&busy);
    assert!(request.contains(NOTE), "{request}");
    assert!(request.contains(&format!("{} `sleep 300`", sleeper.0.id())));
    assert!(emitted.contains(NOTE), "the note row is emitted: {emitted}");
    reply(&pool, &agent).await;

    let (next, _) = turn(&executor, &agent, "third").await;
    assert_eq!(
        texts(&next[..busy.len()]),
        texts(&busy),
        "the next request extends the previous one unchanged"
    );
    assert_eq!(texts(&next).matches(NOTE).count(), 1, "unchanged set");

    let entries = db::get_history_entries(&pool, &agent.id, 50, 0, Default::default())
        .await
        .unwrap();
    let second = entries
        .iter()
        .find(|e| e.to_string().contains("second"))
        .unwrap();
    assert_eq!(second["origin"], "user");
    assert!(!second.to_string().contains(NOTE), "user bubble: {second}");
    let notes: Vec<_> = entries
        .iter()
        .filter(|e| e.to_string().contains(NOTE))
        .collect();
    assert_eq!(notes.len(), 1, "{entries:?}");
    assert_eq!(notes[0]["from"], "system");
    assert_eq!(notes[0]["origin"], "runtime");
    assert!(notes[0].get("message_id").is_none_or(|id| id.is_null()));
    let inbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE to_agent = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(inbox, 3, "the note never enters the inbox");

    sleeper.0.kill().unwrap();
    sleeper.0.wait().unwrap();
    reply(&pool, &agent).await;
    let (after, _) = turn(&executor, &agent, "fourth").await;
    assert!(texts(&after).contains("have all exited"), "{after:?}");
    reply(&pool, &agent).await;
    let (settled, _) = turn(&executor, &agent, "fifth").await;
    assert_eq!(texts(&settled).matches("have all exited").count(), 1);
}

#[tokio::test]
async fn a_fork_neither_inherits_the_parents_note_nor_notes_an_exit() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let parent = db::create_agent(&pool, "Parent", None, None, None, None, None, None, false)
        .await
        .unwrap();
    db::append_history_message(&pool, &parent.id, &ChatMessage::user("hi"), None, None)
        .await
        .unwrap();
    let note = format!("[runtime] {NOTE} (1): 7 `sleep 300`.");
    db::append_history_message(
        &pool,
        &parent.id,
        &ChatMessage::user(note.as_str()),
        None,
        Some("system"),
    )
    .await
    .unwrap();
    let snapshot = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "Fork", None, None, None, None, None, None, &parent.id, snapshot,
    )
    .await
    .unwrap();
    let inherited = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert!(texts(&inherited).contains("hi"), "{inherited:?}");
    assert!(!texts(&inherited).contains(NOTE), "{inherited:?}");
    let executor = executor(pool.clone());
    let (first, _) = turn(&executor, &fork, "go").await;
    assert!(!texts(&first).contains("[runtime]"), "{first:?}");
}
