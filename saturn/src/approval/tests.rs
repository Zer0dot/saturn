use super::*;
use crate::events::EventBus;
use cascade::tests::{FakeJev, FakeLlm};
use serde_json::json;
use std::sync::Arc;

mod answers;
mod chat;
mod drift;
mod evidence;
mod gates;
mod integrations;
mod judges;
mod launch;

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
    launch_drift(&launch)
        .await
        .err()
        .map(|refusal| refusal.reason)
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
    events: EventBus,
    ws: tempfile::TempDir,
    protected: ProtectedPaths,
    judges: JudgeSource,
}

async fn env() -> Env {
    Env {
        pool: crate::test_support::pool().await,
        events: EventBus::channel(16).0,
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
    jev: Option<FakeJev>,
    cheap: Option<FakeLlm>,
    pinned: Option<(&'static str, FakeLlm)>,
) -> (JudgeSource, Option<Arc<FakeLlm>>, Option<Arc<FakeLlm>>) {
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

/// Judges scoring `jev` (when given) with `llm` as the cheap second layer.
fn judged_by(jev: Option<f64>, llm: FakeLlm) -> (JudgeSource, Arc<FakeLlm>) {
    let (judges, cheap, _) = fake_judges(jev.map(FakeJev::p), Some(llm), None);
    (judges, cheap.expect("cheap judge"))
}

fn blocked_by(decision: &Decision) -> Option<DecisionSource> {
    match decision {
        Decision::Block { source, .. } => Some(*source),
        Decision::Allow => None,
    }
}

async fn save(env: &Env, mode: Mode, rules: &Rules) {
    save_settings(&env.pool, mode, rules, None).await.unwrap();
}

async fn save_auto_defaults(env: &Env) {
    save(env, Mode::Auto, &Rules::default()).await;
}

async fn set(env: &Env, key: &str, value: &str) {
    crate::db::set_setting(&env.pool, key, value).await.unwrap();
}

/// A recorded classifier decision row.
async fn decision_row(
    env: &Env,
    id: &str,
    agent: &str,
    tool: &str,
    decision: &str,
    jev_p: Option<f64>,
    at: i64,
) {
    sqlx::query(
        "INSERT INTO approval_decisions \
         (id, agent_id, tool, summary, decision, reason, source, jev_p, created_at) \
         VALUES (?, ?, ?, 's', ?, '', 'classifier', ?, ?)",
    )
    .bind(id)
    .bind(agent)
    .bind(tool)
    .bind(decision)
    .bind(jev_p)
    .bind(at)
    .execute(&env.pool)
    .await
    .unwrap();
}

const POLL: &str = "sh poll.sh";

/// Writes `poll.sh` and pins the `sh poll.sh` watcher as `ctx` approved it.
async fn watch_poll(ctx: &ApprovalCtx<'_>, body: &str) {
    std::fs::write(ctx.workspace_dir.unwrap().join("poll.sh"), body).unwrap();
    let args = json!({"name": "w", "poll_command": POLL});
    after_allow(ctx, "create_watcher", &args).await;
}

/// Drift of agent-1's `sh poll.sh` watcher, re-judged by `judges` if given.
async fn poll_drift(env: &Env, judges: Option<JudgeSource>) -> Option<String> {
    let drift = drift_of(env, LaunchKind::Watcher, POLL, Some(env.ws.path()), None);
    match judges {
        Some(judges) => with_launch_judges(judges, drift).await,
        None => drift.await,
    }
}

/// An integration of `kind` owned by and attached to agent `id`.
async fn attached(
    pool: &SqlitePool,
    id: &str,
    kind: &str,
    title: &str,
    config: &Value,
) -> crate::db::Integration {
    let config = config.to_string();
    let row = crate::db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config,
        true,
        "self_only",
        "agent",
        id,
    )
    .await
    .unwrap();
    crate::db::create_agent_integration(pool, id, &row.id)
        .await
        .unwrap();
    row
}

async fn store_layer(env: &Env, enabled: bool, model: SecondLayerModel) {
    let layer = SecondLayer { enabled, model };
    save_settings(&env.pool, Mode::Auto, &Rules::default(), Some(&layer))
        .await
        .unwrap();
}

const JUDGED: &str = "python3 x.py";

async fn agent(pool: &SqlitePool, title: &str) -> String {
    crate::test_support::agent(pool, title).await.id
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
        crate::db::NewMessage {
            msg_type,
            callback_id,
            ..crate::db::NewMessage::new(&sender, to, payload)
        },
    )
    .await
    .unwrap();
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
