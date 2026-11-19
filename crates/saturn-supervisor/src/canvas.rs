//! One supervised canvas: a runtime (the image entrypoint in `ROLE=runtime`)
//! and its viz server, each in its own process group, restarted together.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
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
// The supervised child entrypoint propagates this intentional runtime exit.
const IMPORT_RESTART_EXIT_CODE: i32 = 75;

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
    Imported,
    Stopped,
}

impl Run {
    fn set(&self, state: State, restarts: u32) {
        if let Some(canvas) = self.table.write().unwrap().get_mut(&self.id) {
            canvas.state = state;
            canvas.restarts = restarts;
        }
    }

    fn viz_path(&self) -> PathBuf {
        self.config.canvas_base.join(&self.id).join("state/viz.db")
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
            .env("SATURN_SUPERVISED_CANVAS", "1")
            // The runtime stages backups against the same DB the child viz opens,
            // even when the parent has an explicit Fly viz path.
            .env("SATURN_DATABASE__VIZ_PATH", self.viz_path())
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
            .env("VIZ_DB_PATH", self.viz_path())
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
            if matches!(outcome, Outcome::Imported) {
                // The old runtime and viz are already stopped; this is not a crash.
                continue;
            }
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
                status = runtime.child.wait() => {
                    break if status.ok().and_then(|status| status.code()) == Some(IMPORT_RESTART_EXIT_CODE) {
                        Outcome::Imported
                    } else {
                        Outcome::Exited
                    };
                }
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

    /// Whether a process that is not a zombie is still in the group.
    ///
    /// `killpg(pgid, 0)` also succeeds while only zombies remain, and nothing
    /// but their parent can remove those. A member orphaned at stop goes to
    /// PID 1, and a PID 1 that never reaps (a container whose init is
    /// `sleep`) leaves it a zombie for good, so the group would never look
    /// empty. A zombie holds nothing, so it does not count.
    fn occupied(&self) -> bool {
        live_members(self.pgid).unwrap_or_else(|| self.signal(0))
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
        while self.occupied() {
            if tokio::time::Instant::now() >= deadline {
                self.signal(libc::SIGKILL);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Whether `/proc` lists a member of group `pgid` that is not a zombie, or
/// `None` when `/proc` cannot be read.
fn live_members(pgid: libc::pid_t) -> Option<bool> {
    let entries = std::fs::read_dir("/proc").ok()?;
    Some(entries.flatten().any(|entry| {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        // A process can exit between the listing and this read; it is gone.
        std::fs::read_to_string(entry.path().join("stat"))
            .is_ok_and(|stat| live_in_group(&stat, pgid))
    }))
}

/// `/proc/<pid>/stat` after the command name is `state ppid pgrp ...`; the
/// name is in parentheses and may itself contain spaces or parentheses.
fn live_in_group(stat: &str, pgid: libc::pid_t) -> bool {
    let mut fields = stat
        .rsplit_once(')')
        .map_or("", |(_, rest)| rest)
        .split_whitespace();
    let state = fields.next();
    let pgrp = fields
        .nth(1)
        .and_then(|field| field.parse::<libc::pid_t>().ok());
    pgrp == Some(pgid) && !matches!(state, Some("Z" | "X") | None)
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

    #[test]
    fn only_a_member_that_is_not_a_zombie_occupies_a_group() {
        assert!(live_in_group("40 (sh) S 1 40 40 0 -1", 40));
        assert!(live_in_group("41 (a) b (c)) R 40 40 40 0 -1", 40));
        assert!(!live_in_group("42 (sleep) Z 1 40 40 0 -1", 40));
        assert!(!live_in_group("43 (sleep) X 1 40 40 0 -1", 40));
        assert!(!live_in_group("44 (sh) S 1 41 41 0 -1", 40));
        assert!(!live_in_group("45 (sh)", 40));
        assert!(!live_in_group("", 40));
    }

    /// `(pid, ppid, state)` of every process `/proc` lists in group `pgid`.
    #[cfg(target_os = "linux")]
    fn members(pgid: libc::pid_t) -> Vec<(libc::pid_t, libc::pid_t, String)> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let fields: Vec<_> = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .collect();
            if fields[2].parse() == Ok(pgid) {
                found.push((pid, fields[1].parse().unwrap(), fields[0].to_owned()));
            }
        }
        found
    }

    /// Stopping a canvas must finish once only zombies remain in its group,
    /// even when nothing ever reaps them (#532).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminate_ends_when_only_unreaped_zombies_remain() {
        // This test process stands in for a PID 1 that never reaps: orphans of
        // the group are re-parented to it, and it never waits for them.
        // SAFETY: prctl with integer arguments only.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & exit 0"]);
        let mut group = spawn(command).unwrap();
        group.child.wait().await.unwrap();
        let orphan = members(group.pgid);
        assert!(
            matches!(orphan.as_slice(), [(_, parent, state)]
                if *parent == std::process::id() as libc::pid_t && state != "Z"),
            "the group keeps one live member orphaned to this process: {orphan:?}"
        );
        let member = orphan[0].0;

        tokio::time::timeout(STOP_GRACE + Duration::from_secs(5), group.terminate())
            .await
            .expect("stop kept waiting on a group of zombies");

        // The member died but is still there, unreaped: the case was exercised.
        assert_eq!(
            members(group.pgid),
            [(member, std::process::id() as libc::pid_t, "Z".to_owned())]
        );
        assert!(group.signal(0), "killpg still reports a group of zombies");
        // SAFETY: member is our own zombie child; reaping it is all this does.
        assert_eq!(
            unsafe { libc::waitpid(member, std::ptr::null_mut(), 0) },
            member
        );
    }
}
