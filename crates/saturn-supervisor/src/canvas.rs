//! One supervised canvas: a runtime (the image entrypoint in `ROLE=runtime`)
//! and its viz server, each in its own process group, restarted together.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::registry;
use crate::retirement::Retirement;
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
    pub stopped: watch::Receiver<bool>,
    pub forwarding: Arc<tokio::sync::RwLock<()>>,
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
    ordinal: u32,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    forwarding: Arc<tokio::sync::RwLock<()>>,
}

pub struct Supervisor {
    config: Arc<Config>,
    table: Table,
    client: Client,
    running: HashMap<String, Running>,
    retirement: Option<Arc<Retirement>>,
    draining: HashMap<String, Arc<tokio::sync::RwLock<()>>>,
}

impl Supervisor {
    pub fn new(config: Arc<Config>, table: Table, client: Client) -> Self {
        Self {
            config,
            table,
            client,
            running: HashMap::new(),
            retirement: None,
            draining: HashMap::new(),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn managed(
        config: Arc<Config>,
        table: Table,
        client: Client,
        ownership: crate::keeper::Ownership,
    ) -> Self {
        let mut supervisor = Self::new(config, table, client);
        supervisor.retirement = Some(Arc::new(ownership.0));
        supervisor
    }

    async fn storage(&mut self) -> Option<Arc<Retirement>> {
        if self.retirement.is_none() {
            let path = self.config.canvas_base.clone();
            match tokio::task::spawn_blocking(move || Retirement::open(&path)).await {
                Ok(Ok(retirement)) => self.retirement = Some(Arc::new(retirement)),
                Ok(Err(error)) => tracing::warn!(%error, "canvas storage unavailable"),
                Err(error) => tracing::warn!(%error, "canvas storage open failed"),
            }
        }
        self.retirement.clone()
    }

    fn occupied(&self, id: &str) -> bool {
        self.running.contains_key(id) || self.draining.contains_key(id)
    }

    /// Bring the running set in line with the registry.
    async fn reconcile(&mut self, snapshot: registry::Snapshot) {
        let gone: Vec<_> = self
            .running
            .extract_if(|id, running| !snapshot.is_active(id, running.ordinal))
            .collect();
        for (_, running) in &gone {
            let _ = running.stop.send(true);
        }
        for (id, running) in gone {
            let _ = running.task.await;
            self.table.write().unwrap().remove(&id);
            self.draining.insert(id, running.forwarding);
        }
        self.draining
            .retain(|_, forwarding| forwarding.try_write().is_err());
        if snapshot.active.is_empty() && snapshot.pending.is_empty() {
            return;
        }
        let Some(retirement) = self.storage().await else {
            return;
        };
        for entry in snapshot.active {
            if self.occupied(&entry.id) {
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
            let (stop, stopped) = watch::channel(false);
            let forwarding = Arc::new(tokio::sync::RwLock::new(()));
            let canvas = Canvas {
                api_port,
                viz_port,
                state: State::Starting,
                restarts: 0,
                stopped,
                forwarding: forwarding.clone(),
            };
            self.table
                .write()
                .unwrap()
                .insert(entry.id.clone(), canvas.clone());
            let run = Run {
                config: self.config.clone(),
                table: self.table.clone(),
                client: self.client.clone(),
                id: entry.id.clone(),
                canvas,
                retirement: retirement.clone(),
            };
            tracing::info!(id = entry.id, api_port, viz_port, "supervising canvas");
            self.running.insert(
                entry.id,
                Running {
                    ordinal: entry.ordinal,
                    stop,
                    task: tokio::spawn(run.run()),
                    forwarding,
                },
            );
        }
        let pending: Vec<_> = snapshot
            .pending
            .into_iter()
            .filter(|id| !self.occupied(id))
            .collect();
        if !pending.is_empty() {
            let store = self.config.store.clone();
            let result = tokio::task::spawn_blocking(move || {
                for id in pending {
                    if let Err(error) = retirement.quarantine(&id) {
                        tracing::warn!(%id, %error, "canvas quarantine pending");
                    } else if let Err(error) = registry::mark_quarantined(&store, &id) {
                        tracing::warn!(%id, %error, "canvas quarantine completion not committed");
                    }
                }
            })
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "canvas quarantine task failed");
            }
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
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut after = String::new();
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                _ = tick.tick() => {
                    let store = self.config.store.clone();
                    let cursor = after.clone();
                    match tokio::task::spawn_blocking(move || registry::snapshot(&store, &cursor)).await {
                        Ok(Ok(snapshot)) => {
                            after = if snapshot.pending.len() == registry::RETIREMENT_BATCH {
                                snapshot.pending.last().cloned().unwrap_or_default()
                            } else {
                                String::new()
                            };
                            self.reconcile(snapshot).await;
                        }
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
    retirement: Arc<Retirement>,
}

enum Outcome {
    Exited,
    Imported,
    Stopped,
    Uncertain,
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
            // even when the parent has an explicit viz path.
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
            .env(
                "VIZ_RUNTIME_API",
                format!(
                    "http://127.0.0.1:{}/c/{}/api/v1",
                    self.canvas.api_port, self.id
                ),
            )
            .env("VIZ_DB_PATH", self.viz_path())
            .env("HOME", state.join("core-home"))
            .env("SQLITE_TMPDIR", state.join("sqlite-tmp"));
        command
    }

    async fn run(self) {
        let retirement = self.retirement.clone();
        let id = self.id.clone();
        if let Err(error) = blocking(move || retirement.begin(&id)).await {
            tracing::warn!(id = self.id, %error, "canvas launch ownership unavailable");
            self.set(State::Failed, 0);
            return;
        }
        if self.run_lives().await {
            let retirement = self.retirement.clone();
            let id = self.id.clone();
            if let Err(error) = blocking(move || retirement.stopped(&id)).await {
                tracing::warn!(id = self.id, %error, "canvas stop could not be recorded");
            }
        }
    }

    async fn run_lives(&self) -> bool {
        let mut exits: VecDeque<Instant> = VecDeque::new();
        let mut restarts = 0;
        while !*self.canvas.stopped.borrow() {
            self.set(State::Starting, restarts);
            let outcome = self.serve(restarts).await;
            match outcome {
                Outcome::Stopped => break,
                Outcome::Uncertain => {
                    self.set(State::Failed, restarts);
                    return false;
                }
                Outcome::Exited | Outcome::Imported => {}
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
                _ = until_stopped(self.canvas.stopped.clone()) => break,
            }
        }
        true
    }

    async fn spawn(&self, command: Command) -> Result<Option<Group>, String> {
        let store = self.config.store.clone();
        let id = self.id.clone();
        tokio::task::spawn_blocking(move || registry::launch(&store, &id, || spawn(command)))
            .await
            .map_err(|error| error.to_string())?
    }

    /// One life of the canvas: runtime up, viz up, ready, until either exits.
    async fn serve(&self, restarts: u32) -> Outcome {
        let mut runtime = match self.spawn(self.runtime()).await {
            Ok(Some(child)) => child,
            Ok(None) => return Outcome::Stopped,
            Err(error) => {
                tracing::error!(id = self.id, %error, "cannot start canvas runtime");
                return Outcome::Exited;
            }
        };
        let mut viz: Option<Group> = None;
        let mut poll = tokio::time::interval(Duration::from_millis(250));
        let outcome = loop {
            tokio::select! {
                biased;
                _ = until_stopped(self.canvas.stopped.clone()) => break Outcome::Stopped,
                status = runtime.exited() => {
                    break if status.ok().flatten() == Some(IMPORT_RESTART_EXIT_CODE) {
                        Outcome::Imported
                    } else {
                        Outcome::Exited
                    };
                }
                _ = exited(&mut viz) => break Outcome::Exited,
                _ = poll.tick(), if self.table_state() == State::Starting => {
                    if viz.is_none() {
                        // The bare /health stays unprefixed on every runtime.
                        let status = tokio::select! {
                            biased;
                            _ = until_stopped(self.canvas.stopped.clone()) => break Outcome::Stopped,
                            status = self.client.status(self.canvas.api_port, "/health") => status,
                        };
                        if status != Some(200) {
                            continue;
                        }
                        match self.spawn(self.viz()).await {
                            Ok(Some(child)) => viz = Some(child),
                            Ok(None) => break Outcome::Stopped,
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
        let (runtime, viz) = tokio::join!(runtime.terminate(), async {
            if let Some(viz) = &mut viz {
                viz.terminate().await
            } else {
                Ok(())
            }
        });
        if let Err(error) = runtime.and(viz) {
            tracing::error!(id = self.id, %error, "canvas stop uncertain; preserving launch record");
            return Outcome::Uncertain;
        }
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
pub(crate) async fn until_stopped(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

async fn exited(group: &mut Option<Group>) {
    match group {
        Some(group) => {
            let _ = group.exited().await;
        }
        None => std::future::pending().await,
    }
}

/// Hold the unreaped group leader until all group signals are finished. The
/// kernel cannot recycle its group number even if the leader already exited.
struct Group {
    child: Child,
    pgid: libc::pid_t,
}

fn spawn(mut command: Command) -> io::Result<Group> {
    let child = command.stdin(Stdio::null()).process_group(0).spawn()?;
    let pgid = child
        .id()
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .ok_or_else(|| io::Error::other("child has no pid"))?;
    Ok(Group { child, pgid })
}

/// Observe a child without releasing its group or session number.
/// Returns -1 for signal death and None for a live child.
pub fn child_exit(pid: libc::pid_t) -> io::Result<Option<i32>> {
    let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: only observe our own child; WNOWAIT never reaps it.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as _,
            status.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    } else {
        // SAFETY: waitid returns a valid siginfo_t when successful.
        let status = unsafe { status.assume_init() };
        if unsafe { status.si_pid() } != 0 {
            return Ok(Some(if status.si_code == libc::CLD_EXITED {
                unsafe { status.si_status() }
            } else {
                -1
            }));
        }
    }
    Ok(None)
}

impl Group {
    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: this group ID is pinned by our unreaped child.
        let result = unsafe { libc::killpg(self.pgid, signal) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    async fn exited(&self) -> io::Result<Option<i32>> {
        loop {
            if let Some(code) = child_exit(self.pgid)? {
                return Ok((code >= 0).then_some(code));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// TERM first so the runtime entrypoint can drain its detached worker
    /// namespace. An escalated stop cannot prove that cleanup ran.
    async fn terminate(&mut self) -> io::Result<()> {
        self.terminate_with_grace(STOP_GRACE).await
    }

    async fn terminate_with_grace(&mut self, grace: Duration) -> io::Result<()> {
        self.signal(libc::SIGTERM)?;
        let deadline = tokio::time::Instant::now() + grace;
        let clean = tokio::time::timeout_at(deadline, self.drain()).await;
        match clean {
            Ok(result) => result,
            Err(_) => {
                self.signal(libc::SIGKILL)?;
                let _ = tokio::time::timeout(Duration::from_secs(2), self.drain()).await;
                Err(io::Error::other(
                    "canvas process group required forced stop",
                ))
            }
        }
    }

    async fn drain(&mut self) -> io::Result<()> {
        self.exited().await?;
        let pgid = self.pgid;
        while blocking(move || live_members(pgid)).await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.child.wait().await?;
        Ok(())
    }
}

/// Scan only after the unreaped leader has exited. Zombie group members have
/// no live resources even under a PID 1 that does not reap their exit status.
fn live_members(pgid: libc::pid_t) -> io::Result<bool> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) if live_in_group(&stat, pgid) => return Ok(true),
            Ok(_) => {}
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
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

    #[tokio::test]
    async fn force_killing_a_group_does_not_claim_orderly_shutdown() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "trap '' TERM; echo ready; exec sleep 600"]);
        command.stdout(Stdio::piped());
        let mut group = spawn(command).unwrap();
        let mut ready = String::new();
        let mut reader = BufReader::new(group.child.stdout.take().unwrap());
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready, "ready\n");
        assert!(group.terminate_with_grace(Duration::ZERO).await.is_err());
        assert!(group.child.try_wait().unwrap().is_some());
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
    /// even when nothing ever reaps them.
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
        group.exited().await.unwrap();
        let orphan: Vec<_> = members(group.pgid)
            .into_iter()
            .filter(|(pid, _, _)| *pid != group.pgid)
            .collect();
        assert!(
            matches!(orphan.as_slice(), [(_, parent, state)]
                if *parent == std::process::id() as libc::pid_t && state != "Z"),
            "the group keeps one live member orphaned to this process: {orphan:?}"
        );
        let member = orphan[0].0;

        tokio::time::timeout(STOP_GRACE + Duration::from_secs(5), group.terminate())
            .await
            .expect("stop kept waiting on a group of zombies")
            .unwrap();

        // The member died but is still there, unreaped: the case was exercised.
        assert_eq!(
            members(group.pgid),
            [(member, std::process::id() as libc::pid_t, "Z".to_owned())]
        );
        // SAFETY: member is our own zombie child; reaping it is all this does.
        assert_eq!(
            unsafe { libc::waitpid(member, std::ptr::null_mut(), 0) },
            member
        );
    }
}
