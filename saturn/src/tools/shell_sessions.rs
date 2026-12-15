//! Runtime-owned, agent-owned jobs. No model/provider or turn owns a child.
//! Output lives in a server-private tempfile; only owner-authorized tools read it.
use super::{
    oneshot::{OneshotOpts, OneshotOutput},
    ToolContext,
};
use crate::{
    db,
    events::{self, SystemEvent},
};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, Notify},
};

mod preview;
mod process;
pub(crate) use preview::bound_preview;
use process::run;
pub(crate) use process::Foreground;

const PREVIEW: usize = 50_000;
const OUTPUT_LIMIT: u64 = 64 * 1024 * 1024;

// Block file-tool bypass of owner-only shell_read. OS isolation remains the
// primary defense for arbitrary bash, just as for the existing credential paths.
static ARTIFACTS: std::sync::OnceLock<Mutex<Vec<std::sync::Weak<tempfile::TempDir>>>> =
    std::sync::OnceLock::new();
pub(crate) fn private_artifact(path: &std::path::Path) -> bool {
    let mut roots = ARTIFACTS.get_or_init(Default::default).lock().unwrap();
    roots.retain(|root| root.strong_count() > 0);
    roots
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .any(|root| path.starts_with(root.path()))
}

#[cfg(test)]
pub(crate) fn track_artifact_for_test(root: &Arc<tempfile::TempDir>) {
    ARTIFACTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .push(Arc::downgrade(root));
}

/// Live private artifact roots, for inode checks that a path prefix misses.
pub(crate) fn private_artifact_roots() -> Vec<std::path::PathBuf> {
    let mut roots = ARTIFACTS.get_or_init(Default::default).lock().unwrap();
    roots.retain(|root| root.strong_count() > 0);
    roots
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .map(|root| root.path().to_path_buf())
        .collect()
}

#[derive(Default)]
pub(crate) struct Manager {
    owners: AsyncMutex<HashMap<String, Vec<Arc<Session>>>>,
    live: Mutex<HashMap<String, Vec<std::sync::Weak<Session>>>>,
}
/// Shared by clones of a runtime configuration, never serialized/restored.
#[derive(Clone, Default)]
pub struct ShellRuntime(Arc<Manager>);
impl std::fmt::Debug for ShellRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShellRuntime")
    }
}
impl ShellRuntime {
    pub(crate) fn prompt(&self, owner: &str) -> Vec<String> {
        self.0
            .live
            .lock()
            .unwrap()
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(std::sync::Weak::upgrade)
            .filter(|s| s.managed.load(Ordering::SeqCst) && !s.done.load(Ordering::SeqCst))
            .map(|s| s.prompt_state())
            .collect()
    }
    /// Leader pids of the owner's running shell sessions.
    pub(crate) fn live_leaders(&self, owner: &str) -> Vec<u32> {
        self.0
            .live
            .lock()
            .unwrap()
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(std::sync::Weak::upgrade)
            .filter(|s| !s.done.load(Ordering::SeqCst))
            .filter_map(|s| s.leader)
            .collect()
    }
    pub(crate) fn manager(&self) -> Arc<Manager> {
        self.0.clone()
    }
}
impl Drop for Manager {
    fn drop(&mut self) {
        for session in self.owners.get_mut().values().flatten() {
            session.kill.store(true, Ordering::SeqCst);
            session.changed.notify_one();
        }
    }
}

#[derive(Default)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    state: Option<&'static str>,
    exit_code: Option<i32>,
    error: Option<String>,
}

pub(crate) struct Session {
    pub id: String,
    call_id: String,
    owner: String,
    leader: Option<u32>,
    last_used: Mutex<Instant>,
    pub managed: AtomicBool,
    pushed: AtomicBool,
    pub done: AtomicBool,
    kill: AtomicBool,
    changed: Notify,
    finished: Notify,
    stdin: AsyncMutex<Option<tokio::process::ChildStdin>>,
    output: Mutex<CapturedOutput>,
    bytes: AtomicU64,
    artifact: Arc<tempfile::TempDir>,
    pool: SqlitePool,
    events: tokio::sync::broadcast::Sender<SystemEvent>,
}

impl Session {
    pub fn promote(self: &Arc<Self>) {
        self.managed.store(true, Ordering::SeqCst);
        self.changed.notify_one();
        let session = self.clone();
        tokio::spawn(async move {
            session.push().await;
        });
    }
    async fn push(&self) {
        if !self.done.load(Ordering::SeqCst) || !self.managed.load(Ordering::SeqCst) {
            return;
        }
        // Serialize with termination/restore and admission; never push into a
        // terminated agent or after its workspace has been deleted.
        let _fence = crate::workspace::lock_agent_workspace(&self.owner).await;
        let Ok(Some(agent)) = db::get_agent(&self.pool, &self.owner).await else {
            return;
        };
        if agent.status == db::AgentStatus::Terminated || self.pushed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut snapshot = self.snapshot();
        bound_preview(&mut snapshot, 28000);
        let payload = format!("Shell completion: {}\n{}\nUse shell_read only if more output is needed; do not poll running handles.", self.id, snapshot);
        match db::create_message(
            &self.pool,
            &db::MessageSender::System,
            &self.owner,
            db::MessageType::System,
            db::Urgency::Normal,
            None,
            &payload,
            None,
            None,
        )
        .await
        {
            Ok(message) => events::emit_message_sent_with_payload(
                &self.events,
                &message,
                // Runtime output may contain secrets. Never project it canvas-wide.
                "Shell process completed (owner-private output)".into(),
            ),
            Err(error) => {
                self.pushed.store(false, Ordering::SeqCst);
                tracing::error!(%error, "shell completion enqueue failed");
            }
        }
    }
    pub fn status(&self) -> serde_json::Value {
        self.status_for(&self.output.lock().unwrap())
    }
    fn status_for(&self, out: &CapturedOutput) -> serde_json::Value {
        serde_json::json!({"handle":self.id,"call_id":self.call_id,"state":out.state.unwrap_or("running"),"running":out.state.is_none(),
            "exit_code":out.exit_code,"error":out.error,"output_bytes":self.bytes.load(Ordering::SeqCst),
            "artifact":self.artifact.path().join("output")})
    }
    pub fn snapshot(&self) -> serde_json::Value {
        let out = self.output.lock().unwrap();
        let mut status = self.status_for(&out);
        status["stdout"] = serde_json::json!(String::from_utf8_lossy(
            &out.stdout[..out.stdout.len().min(PREVIEW)]
        ));
        status["stderr"] = serde_json::json!(String::from_utf8_lossy(
            &out.stderr[..out.stderr.len().min(PREVIEW)]
        ));
        status["stdout_truncated"] = serde_json::json!(out.stdout.len() > PREVIEW);
        status["stderr_truncated"] = serde_json::json!(out.stderr.len() > PREVIEW);
        if out.state.is_none() {
            status["note"] = serde_json::json!("Completion is pushed to your inbox. Do not poll. Long-lived commands must run in the foreground and retain their handle.");
        }
        status
    }
    pub async fn wait(&self, duration: Duration) {
        let notified = self.finished.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.done.load(Ordering::SeqCst) {
            let _ = tokio::time::timeout(duration, notified).await;
        }
    }
    pub async fn stop(&self) {
        self.kill.store(true, Ordering::SeqCst);
        self.changed.notify_one();
        // Runner owns bounded reap and signals after readers are stopped.
        while !self.done.load(Ordering::SeqCst) {
            self.wait(Duration::from_secs(1)).await;
        }
    }
    pub async fn result(&self) -> Result<OneshotOutput, String> {
        let code = {
            let out = self.output.lock().unwrap();
            if let Some(error) = &out.error {
                return Err(error.clone());
            }
            out.exit_code.unwrap_or(-1)
        };
        let stdout = tokio::fs::read(self.artifact.path().join("stdout"))
            .await
            .map_err(|e| e.to_string())?;
        let stderr = tokio::fs::read(self.artifact.path().join("stderr"))
            .await
            .map_err(|e| e.to_string())?;
        Ok(OneshotOutput {
            stdout,
            stderr,
            exit_code: code,
        })
    }
    pub async fn read(&self, offset: u64, stream: &str) -> Result<serde_json::Value, String> {
        use tokio::io::AsyncSeekExt;
        let state = self.status();
        let path = match stream {
            "stdout" | "stderr" => stream,
            "merged" => "output",
            _ => return Err("stream must be stdout, stderr or merged".into()),
        };
        let mut file = tokio::fs::File::open(self.artifact.path().join(path))
            .await
            .map_err(|e| e.to_string())?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        let total = file.metadata().await.map_err(|e| e.to_string())?.len();
        file.take(PREVIEW as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        let mut page =
            serde_json::json!({"handle":self.id,"offset":offset,"stream":stream,"state":state});
        page["total_bytes"] = serde_json::json!(total);
        preview::set_page(&mut page, &bytes);
        Ok(page)
    }
    pub async fn close_stdin(&self) {
        *self.stdin.lock().await = None;
    }
    pub fn prompt_state(&self) -> String {
        format!(
            "handle={} running={}",
            self.id,
            !self.done.load(Ordering::SeqCst)
        )
    }
    pub async fn write(&self, input: &str) -> Result<(), String> {
        if input.len() > PREVIEW {
            return Err("input exceeds 50000 bytes".into());
        }
        let mut stdin = self.stdin.lock().await;
        let pipe = stdin.as_mut().ok_or("stdin is closed")?;
        tokio::time::timeout(Duration::from_secs(5), pipe.write_all(input.as_bytes()))
            .await
            .map_err(|_| {
                "stdin write timed out; partial input may have been delivered".to_string()
            })?
            .map_err(|e| e.to_string())
    }
}

impl Manager {
    pub async fn lookup(&self, owner: &str, id: &str) -> Option<Arc<Session>> {
        let owners = self.owners.lock().await;
        let session = owners.get(owner)?.iter().find(|s| s.id == id)?.clone();
        *session.last_used.lock().unwrap() = Instant::now();
        Some(session)
    }
    pub async fn list(&self, owner: &str) -> Vec<serde_json::Value> {
        self.owners
            .lock()
            .await
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|s| s.managed.load(Ordering::SeqCst))
            .map(|s| s.status())
            .collect()
    }
    pub async fn terminate(&self, owner: &str) {
        self.live.lock().unwrap().remove(owner);
        let sessions = self.owners.lock().await.remove(owner).unwrap_or_default();
        for session in sessions {
            session.stop().await;
        }
    }
    pub async fn start(
        self: &Arc<Self>,
        ctx: &ToolContext<'_>,
        call_id: &str,
        opts: OneshotOpts<'_>,
    ) -> Result<Arc<Session>, String> {
        let _fence = crate::workspace::lock_agent_workspace(ctx.agent_id).await;
        let agent = db::get_agent(ctx.pool, ctx.agent_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("agent not found")?;
        if agent.status == db::AgentStatus::Terminated {
            return Err("agent terminated".into());
        }
        let mut owners = self.owners.lock().await;
        let sessions = owners.entry(ctx.agent_id.into()).or_default();
        let cap = ctx.config.bash.max_sessions.clamp(1, 64);
        while sessions.len() >= cap {
            let candidate = prune_candidate(
                sessions.iter().enumerate().map(|(i, s)| {
                    (
                        i,
                        s.done.load(Ordering::SeqCst),
                        *s.last_used.lock().unwrap(),
                    )
                }),
                Instant::now(),
            );
            let Some(index) = candidate else {
                return Err("shell session cap reached; recent live handles protected; shell_kill an old handle".into());
            };
            sessions.remove(index).stop().await;
        }
        let artifact = Arc::new(tempfile::tempdir().map_err(|e| e.to_string())?);
        ARTIFACTS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(Arc::downgrade(&artifact));
        let file = tokio::fs::File::create(artifact.path().join("output"))
            .await
            .map_err(|e| e.to_string())?;
        // Prepare every async resource before the command can have side effects.
        // From spawn through registration and runner handoff there is no await.
        let mut child = super::oneshot::spawn_oneshot(&opts, true).map_err(|e| e.to_string())?;
        let session = Arc::new(Session {
            id: uuid::Uuid::new_v4().to_string(),
            call_id: crate::util::truncate(call_id, 128),
            owner: ctx.agent_id.into(),
            leader: child.id(),
            last_used: Mutex::new(Instant::now()),
            managed: AtomicBool::new(false),
            pushed: AtomicBool::new(false),
            done: AtomicBool::new(false),
            kill: AtomicBool::new(false),
            changed: Notify::new(),
            finished: Notify::new(),
            stdin: AsyncMutex::new(child.take_stdin()),
            output: Mutex::new(CapturedOutput::default()),
            bytes: AtomicU64::new(0),
            artifact,
            pool: ctx.pool.clone(),
            events: ctx.events.clone(),
        });
        sessions.push(session.clone());
        let mut live = self.live.lock().unwrap();
        let handles = live.entry(ctx.agent_id.into()).or_default();
        handles.retain(|s| s.strong_count() > 0);
        handles.push(Arc::downgrade(&session));
        drop(live);
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        let task_session = session.clone();
        let deadline = opts.timeout;
        tokio::spawn(async move {
            run(child, stdout, stderr, file, task_session, deadline).await;
        });
        Ok(session)
    }
}

fn prune_candidate(
    items: impl Iterator<Item = (usize, bool, Instant)>,
    now: Instant,
) -> Option<usize> {
    let items: Vec<_> = items.collect();
    items
        .iter()
        .filter(|(_, done, _)| *done)
        .min_by_key(|(_, _, used)| *used)
        .or_else(|| {
            items
                .iter()
                .filter(|(_, _, used)| {
                    now.saturating_duration_since(*used) >= Duration::from_secs(60)
                })
                .min_by_key(|(_, _, used)| *used)
        })
        .map(|(i, _, _)| *i)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prune_exited_first_then_oldest_live_protecting_recent() {
        let now = Instant::now();
        let old = now - Duration::from_secs(70);
        let older = now - Duration::from_secs(90);
        assert_eq!(
            prune_candidate([(0, false, older), (1, true, now)].into_iter(), now),
            Some(1)
        );
        assert_eq!(
            prune_candidate(
                [(0, false, old), (1, false, older), (2, false, now)].into_iter(),
                now
            ),
            Some(1)
        );
        assert_eq!(prune_candidate([(0, false, now)].into_iter(), now), None);
    }
    #[tokio::test]
    async fn completed_result_guard_cancellation_pushes_once_and_withholds_public_output() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        db::ensure_system_user(&pool).await.unwrap();
        let agent = db::create_agent(
            &pool,
            "completed-shell",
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
        let (events, mut public) = tokio::sync::broadcast::channel(8);
        let session = Arc::new(Session {
            id: uuid::Uuid::new_v4().to_string(),
            call_id: "test".into(),
            owner: agent.id.clone(),
            leader: None,
            last_used: Mutex::new(Instant::now()),
            managed: AtomicBool::new(false),
            pushed: AtomicBool::new(false),
            done: AtomicBool::new(true),
            kill: AtomicBool::new(false),
            changed: Notify::new(),
            finished: Notify::new(),
            stdin: AsyncMutex::new(None),
            output: Mutex::new(CapturedOutput {
                stdout: b"owner-private-completed-output".to_vec(),
                state: Some("exited"),
                exit_code: Some(0),
                ..Default::default()
            }),
            bytes: AtomicU64::new(0),
            artifact: Arc::new(tempfile::tempdir().unwrap()),
            pool: pool.clone(),
            events,
        });
        // Model the post-exit artifact/RTK interval: result is complete, but the
        // tool future still owns an armed delivery guard until returning it.
        drop(Foreground(session.clone(), true));
        session.push().await;
        session.push().await;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE to_agent=?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let event = public.recv().await.unwrap();
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("owner-private-completed-output"));
        let payload: String = sqlx::query_scalar("SELECT payload FROM messages WHERE to_agent=?")
            .bind(&agent.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(payload.contains("owner-private-completed-output"));
    }
}
