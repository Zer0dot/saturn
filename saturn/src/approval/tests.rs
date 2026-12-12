use super::*;
use serde_json::json;

mod answers;
mod drift;
mod evidence;
mod gates;
mod integrations;
mod judges;
mod launch;
mod relay;

async fn drift_of(
    env: &Env,
    kind: LaunchKind,
    key: &str,
    base: Option<&Path>,
    launcher: Option<&str>,
) -> Option<String> {
    drift_as(env, "agent-1", kind, key, base, launcher).await
}

async fn drift_as(
    env: &Env,
    owner: &str,
    kind: LaunchKind,
    key: &str,
    base: Option<&Path>,
    launcher: Option<&str>,
) -> Option<String> {
    let launch = Launch {
        pool: &env.pool,
        events: None,
        native: true,
        kind,
        owner,
        key,
        base,
        launcher,
        judges: None,
        protected: Some(std::sync::Arc::new(env.protected.clone())),
    };
    launch_drift(&launch).await.err()
}

/// Allows every judgment, editing `path` while it judges the first `edits`.
struct EditingJudge {
    path: PathBuf,
    edits: usize,
    calls: Mutex<usize>,
}

impl Completer for EditingJudge {
    fn model(&self) -> &str {
        "editing"
    }

    fn context_tokens(&self) -> usize {
        1_000_000
    }

    fn complete(
        &self,
        _: classifier::Prompt,
    ) -> futures::future::BoxFuture<'_, Result<String, classifier::CallError>> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls <= self.edits {
            std::fs::write(&self.path, format!("edit {} {calls}", self.edits)).unwrap();
        }
        Box::pin(async { Ok(r#"{"allow":true,"reason":"ok"}"#.to_string()) })
    }
}

struct Env {
    pool: SqlitePool,
    events: broadcast::Sender<SystemEvent>,
    ws: tempfile::TempDir,
    protected: ProtectedPaths,
    judges: JudgeSource,
}

async fn env() -> Env {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
        .await
        .unwrap();
    crate::db::run_migrations(&pool).await.unwrap();
    Env {
        pool,
        events: broadcast::channel(16).0,
        ws: tempfile::tempdir().unwrap(),
        protected: ProtectedPaths::default(),
        judges: JudgeSource::default(),
    }
}

fn ctx<'a>(env: &'a Env, native: bool) -> ApprovalCtx<'a> {
    ApprovalCtx {
        pool: &env.pool,
        events: &env.events,
        agent_id: "agent-1",
        parent_id: None,
        role: "tester",
        native_default: native,
        workspace_dir: Some(env.ws.path()),
        shared_dir: None,
        uploads_dir: "",
        mount_dirs: &[],
        path_additions: &[],
        working_dir: None,
        protected_paths: &env.protected,
        judges: &env.judges,
        transcript: &[],
        mcp_tools: None,
    }
}

fn fake_judges(
    jev: Option<cascade::tests::FakeJev>,
    cheap: Option<cascade::tests::FakeLlm>,
    pinned: Option<(&'static str, cascade::tests::FakeLlm)>,
) -> (
    JudgeSource,
    Option<std::sync::Arc<cascade::tests::FakeLlm>>,
    Option<std::sync::Arc<cascade::tests::FakeLlm>>,
) {
    use std::sync::Arc;
    let cheap = cheap.map(Arc::new);
    let pinned = pinned.map(|(id, llm)| (id, Arc::new(llm)));
    let pinned_llm = pinned.as_ref().map(|(_, llm)| llm.clone());
    let resolve: ModelResolver = Arc::new(move |id: &str| match &pinned {
        Some((pinned_id, llm)) if *pinned_id == id => Some(llm.clone() as Arc<dyn Completer>),
        _ => None,
    });
    let source = JudgeSource {
        cheap: cheap.clone().map(|llm| llm as Arc<dyn Completer>),
        resolve: Some(resolve),
        jev: jev.map(|jev| Arc::new(jev) as Arc<dyn Scorer>),
    };
    (source, cheap, pinned_llm)
}

async fn save_auto_defaults(env: &Env) {
    save_settings(&env.pool, Mode::Auto, &Rules::default(), None)
        .await
        .unwrap();
}

async fn store_layer(env: &Env, enabled: bool, model: SecondLayerModel) {
    let layer = SecondLayer { enabled, model };
    save_settings(&env.pool, Mode::Auto, &Rules::default(), Some(&layer))
        .await
        .unwrap();
}

const JUDGED: &str = "python3 x.py";

async fn agent(pool: &SqlitePool, title: &str) -> String {
    crate::db::create_agent(pool, title, None, None, None, None, None, None, false)
        .await
        .unwrap()
        .id
}

async fn message(
    pool: &SqlitePool,
    sender: crate::db::MessageSender,
    to: &str,
    msg_type: crate::db::MessageType,
    payload: &str,
    callback_id: Option<&str>,
) {
    crate::db::create_message(
        pool,
        &sender,
        to,
        msg_type,
        crate::db::Urgency::Normal,
        None,
        payload,
        callback_id,
        None,
    )
    .await
    .unwrap();
}

async fn callback(
    pool: &SqlitePool,
    id: &str,
    from: &str,
    question: &str,
    options: Option<&str>,
    subs: Option<&str>,
    answer: &str,
) {
    sqlx::query(
        "INSERT INTO callbacks (id, sender_kind, sender_id, status, created_at, question, \
             options, sub_questions, response_payload) \
             VALUES (?, 'agent', ?, 'fulfilled', 0, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(from)
    .bind(question)
    .bind(options)
    .bind(subs)
    .bind(answer)
    .execute(pool)
    .await
    .unwrap();
}

async fn answer(pool: &SqlitePool, to: &str, payload: &str, callback_id: Option<&str>) {
    message(
        pool,
        crate::db::MessageSender::User("u".into()),
        to,
        crate::db::MessageType::CallbackResponse,
        payload,
        callback_id,
    )
    .await;
}

async fn say(pool: &SqlitePool, from: crate::db::MessageSender, to: &str, text: &str) {
    message(pool, from, to, crate::db::MessageType::Standard, text, None).await;
}

async fn mcp_row(pool: &SqlitePool, title: &str) -> crate::db::Integration {
    crate::db::create_integration(
        pool,
        "mcp",
        "mcp",
        title,
        &json!({"server_kind": "stdio", "server_target": "npx"}).to_string(),
        true,
        "self_only",
        "user",
        "u",
    )
    .await
    .unwrap()
}

fn relayed_lines(authority: &Authority) -> Vec<String> {
    let line = |(agent, text): &(String, String)| format!("(to agent {agent}) {text}");
    authority.relayed.iter().map(line).collect()
}
