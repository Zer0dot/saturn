//! One supervised canvas: a runtime (the image entrypoint in `ROLE=runtime`)
//! and its viz server, each in its own process group, restarted together.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::registry::{self, Entry};
use crate::router::Client;

const FAILED_RETRY: Duration = Duration::from_secs(60);
const EXIT_WINDOW: Duration = Duration::from_secs(60);
const STOP_GRACE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    Ready,
    Backoff,
    Failed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Ready => "ready",
            State::Backoff => "backoff",
            State::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Canvas {
    pub api_port: u16,
    pub viz_port: u16,
    pub state: State,
    pub restarts: u32,
}

pub type Table = Arc<RwLock<BTreeMap<String, Canvas>>>;

/// Delay before the next start given how many exits fell in the last minute.
pub fn restart_delay(recent_exits: usize) -> (State, Duration) {
    if recent_exits >= 5 {
        return (State::Failed, FAILED_RETRY);
    }
    let seconds = 1u64 << recent_exits.saturating_sub(1).min(5);
    (State::Backoff, Duration::from_secs(seconds.min(30)))
}

struct Running {
    entry: Entry,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub struct Supervisor {
    config: Arc<Config>,
    table: Table,
    client: Client,
    running: HashMap<String, Running>,
}

impl Supervisor {
    pub fn new(config: Arc<Config>, table: Table, client: Client) -> Self {
        Self {
            config,
            table,
            client,
            running: HashMap::new(),
        }
    }

    /// Bring the running set in line with the registry.
    pub async fn reconcile(&mut self, wanted: Vec<Entry>) {
        let gone: Vec<String> = self
            .running
            .iter()
            .filter(|(_, running)| !wanted.contains(&running.entry))
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.stop(&id).await;
        }
        for entry in wanted {
            if self.running.contains_key(&entry.id) {
                continue;
            }
            let Some((api_port, viz_port)) = self.config.ports(entry.ordinal) else {
                tracing::warn!(
                    id = entry.id,
                    ordinal = entry.ordinal,
                    "canvas ordinal has no port slot"
                );
                continue;
            };
            let canvas = Canvas {
                api_port,
                viz_port,
                state: State::Starting,
                restarts: 0,
            };
            self.table
                .write()
                .unwrap()
                .insert(entry.id.clone(), canvas.clone());
            let (stop, stopped) = watch::channel(false);
            let run = Run {
                config: self.config.clone(),
                table: self.table.clone(),
                client: self.client.clone(),
                id: entry.id.clone(),
                canvas,
                stopped,
            };
            tracing::info!(id = entry.id, api_port, viz_port, "supervising canvas");
            self.running.insert(
                entry.id.clone(),
                Running {
                    entry,
                    stop,
                    task: tokio::spawn(run.run()),
                },
            );
        }
    }

    async fn stop(&mut self, id: &str) {
        if let Some(running) = self.running.remove(id) {
            let _ = running.stop.send(true);
            let _ = running.task.await;
            self.table.write().unwrap().remove(id);
        }
    }

    pub async fn shutdown(&mut self) {
        for running in self.running.values() {
            let _ = running.stop.send(true);
        }
        for (id, running) in self.running.drain() {
            let _ = running.task.await;
            self.table.write().unwrap().remove(&id);
        }
    }

    /// Poll the registry until `shutdown` resolves, then stop every canvas.
    pub async fn run(mut self, shutdown: impl std::future::Future<Output = ()>) {
        tokio::pin!(shutdown);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                _ = tick.tick() => {
                    let store = self.config.store.clone();
                    match tokio::task::spawn_blocking(move || registry::read(&store)).await {
                        Ok(Ok(wanted)) => self.reconcile(wanted).await,
                        Ok(Err(error)) => tracing::warn!(error, "canvas registry unreadable; keeping current canvases"),
                        Err(error) => tracing::warn!(%error, "canvas registry read failed"),
                    }
                }
            }
        }
        self.shutdown().await;
    }
}

struct Run {
    config: Arc<Config>,
    table: Table,
    client: Client,
    id: String,
    canvas: Canvas,
    stopped: watch::Receiver<bool>,
}

enum Outcome {
    Exited,
    Stopped,
}

impl Run {
    fn set(&self, state: State, restarts: u32) {
        if let Some(canvas) = self.table.write().unwrap().get_mut(&self.id) {
            canvas.state = state;
            canvas.restarts = restarts;
        }
    }

    fn runtime(&self) -> Command {
        let root = self.config.canvas_base.join(&self.id);
        let mut command = Command::new(&self.config.entrypoint);
        // The entrypoint derives every per-root path itself; the default
        // canvas's values must not reach it.
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("SATURN_TOOLS__BASH__")
                || matches!(
                    &*name,
                    "SATURN_DATABASE__PATH"
                        | "VIZ_DB_PATH"
                        | "SATURN_UPLOADS__DIR"
                        | "SATURN_WORKSPACE__ROOT"
                        | "HOME"
                        | "SQLITE_TMPDIR"
                )
            {
                command.env_remove(&*name);
            }
        }
        command
            .env("ROLE", "runtime")
            .env("SATURN_PATHS__DATA_ROOT", &root)
            .env("SATURN_PATHS__CANVAS_ID", &self.id)
            .env("SATURN_PATHS__USER_STORE", &self.config.store)
            .env("SATURN_SKILLS__DIR", &self.config.skills)
            .env("SATURN_API__HOST", "127.0.0.1")
            .env("SATURN_API__PORT", self.canvas.api_port.to_string())
            .env("SATURN_API__PATH_PREFIX", format!("/c/{}", self.id));
        command
    }

    fn viz(&self) -> Command {
        let state = self.config.canvas_base.join(&self.id).join("state");
        let mut command = Command::new(&self.config.viz);
        command
            .env(
                "VIZ_SERVER_BIND",
                format!("127.0.0.1:{}", self.canvas.viz_port),
            )
            .env("VIZ_DB_PATH", state.join("viz.db"))
            .env("HOME", state.join("core-home"))
            .env("SQLITE_TMPDIR", state.join("sqlite-tmp"));
        command
    }

    async fn run(self) {
        let mut exits: VecDeque<Instant> = VecDeque::new();
        let mut restarts = 0;
        loop {
            self.set(State::Starting, restarts);
            let outcome = self.serve(restarts).await;
            if matches!(outcome, Outcome::Stopped) {
                return;
            }
            restarts += 1;
            let now = Instant::now();
            exits.push_back(now);
            while exits
                .front()
                .is_some_and(|at| now.duration_since(*at) > EXIT_WINDOW)
            {
                exits.pop_front();
            }
            let (state, delay) = restart_delay(exits.len());
            tracing::warn!(
                id = self.id,
                state = state.as_str(),
                ?delay,
                "canvas exited"
            );
            self.set(state, restarts);
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = until_stopped(self.stopped.clone()) => return,
            }
        }
    }

    /// One life of the canvas: runtime up, viz up, ready, until either exits.
    async fn serve(&self, restarts: u32) -> Outcome {
        let mut runtime = match spawn(self.runtime()) {
            Ok(child) => child,
            Err(error) => {
                tracing::error!(id = self.id, %error, "cannot start canvas runtime");
                return Outcome::Exited;
            }
        };
        let mut viz: Option<Group> = None;
        let mut poll = tokio::time::interval(Duration::from_millis(250));
        let outcome = loop {
            tokio::select! {
                _ = runtime.child.wait() => break Outcome::Exited,
                _ = wait(&mut viz) => break Outcome::Exited,
                _ = until_stopped(self.stopped.clone()) => break Outcome::Stopped,
                _ = poll.tick(), if self.table_state() == State::Starting => {
                    if viz.is_none() {
                        // The bare /health stays unprefixed on every runtime.
                        if self.client.status(self.canvas.api_port, "/health").await != Some(200) {
                            continue;
                        }
                        match spawn(self.viz()) {
                            Ok(child) => viz = Some(child),
                            Err(error) => {
                                tracing::error!(id = self.id, %error, "cannot start canvas viz");
                                break Outcome::Exited;
                            }
                        }
                    }
                    if tokio::net::TcpStream::connect(("127.0.0.1", self.canvas.viz_port)).await.is_ok() {
                        tracing::info!(id = self.id, "canvas ready");
                        self.set(State::Ready, restarts);
                    }
                }
            }
        };
        // Nothing is routed to a canvas that is going down.
        if self.table_state() == State::Ready {
            self.set(State::Starting, restarts);
        }
        tokio::join!(runtime.terminate(), async {
            if let Some(viz) = &mut viz {
                viz.terminate().await;
            }
        });
        outcome
    }

    fn table_state(&self) -> State {
        self.table
            .read()
            .unwrap()
            .get(&self.id)
            .map_or(State::Failed, |canvas| canvas.state)
    }
}

/// Resolves once the canvas is told to stop (or its supervisor is gone).
async fn until_stopped(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

async fn wait(group: &mut Option<Group>) {
    match group {
        Some(group) => {
            let _ = group.child.wait().await;
        }
        None => std::future::pending().await,
    }
}

/// A child that leads its own process group, so its whole tree can be signalled.
struct Group {
    child: Child,
    pgid: libc::pid_t,
}

fn spawn(mut command: Command) -> std::io::Result<Group> {
    let child = command.stdin(Stdio::null()).process_group(0).spawn()?;
    let pgid = child
        .id()
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .ok_or_else(|| std::io::Error::other("child has no pid"))?;
    Ok(Group { child, pgid })
}

impl Group {
    fn signal(&self, signal: libc::c_int) -> bool {
        // SAFETY: killpg takes plain integers; pgid is a group this process created.
        unsafe { libc::killpg(self.pgid, signal) == 0 }
    }

    /// TERM the group, give it the grace period, then KILL what is left.
    async fn terminate(&mut self) {
        self.signal(libc::SIGTERM);
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        // Reap the leader first: a zombie leader keeps the group visible.
        if tokio::time::timeout_at(deadline, self.child.wait())
            .await
            .is_err()
        {
            self.signal(libc::SIGKILL);
            let _ = self.child.wait().await;
        }
        while self.signal(0) {
            if tokio::time::Instant::now() >= deadline {
                self.signal(libc::SIGKILL);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_a_cap_then_fails() {
        let seconds: Vec<_> = (1..=6).map(restart_delay).collect();
        assert_eq!(seconds[0], (State::Backoff, Duration::from_secs(1)));
        assert_eq!(seconds[1], (State::Backoff, Duration::from_secs(2)));
        assert_eq!(seconds[3], (State::Backoff, Duration::from_secs(8)));
        assert_eq!(seconds[4], (State::Failed, Duration::from_secs(60)));
        assert_eq!(seconds[5], (State::Failed, Duration::from_secs(60)));
    }

    #[test]
    fn ports_follow_the_ordinal_and_never_wrap() {
        let config = Config {
            bind: "127.0.0.1:3200".parse().unwrap(),
            store: "/x".into(),
            canvas_base: "/x".into(),
            port_base: 3300,
            entrypoint: "/x".into(),
            viz: "/x".into(),
            skills: "/x".into(),
        };
        assert_eq!(config.ports(1), Some((3302, 3303)));
        assert_eq!(config.ports(32), Some((3364, 3365)));
        assert_eq!(config.ports(31117), Some((65534, 65535)));
        assert_eq!(config.ports(31118), None);
        assert_eq!(config.ports(u32::MAX), None);
    }
}
