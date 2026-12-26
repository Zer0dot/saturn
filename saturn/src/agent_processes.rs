//! Agent-owned leftover background processes: attribute, list, keep, reap.
//! `bash` children carry `OWNER_ENV=<instance>/<agent id>`; only a process
//! whose environ is unreadable inherits its parent's owner. Terminal, GUI and
//! shared-server processes, and any marked process hosting foreign work, are
//! never attributed. Linux reads procfs; elsewhere everything is a no-op.

use crate::db::{self, AgentStatus};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// Non-secret ownership marker injected into every agent `bash` environment.
pub const OWNER_ENV: &str = "AGENT_PROCESS_OWNER";

const INSTANCE_KEY: &str = "agent_process_instance";
const KEPT_PREFIX: &str = "agent_kept_processes:";
const TERM_GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);
const COMMAND_CHARS: usize = 120;
const NOTE_ENTRIES: usize = 3;
const NOTE_PREFIX: &str = "Your background processes";
const NOTE_EXITED: &str = "Your background processes have all exited.";
const NOTE_LOST: &str = " These shell handles are gone and will send no completion report: ";
const SHELL_PREFIX: &str = "agent_shell:";
/// How the message that reports an ended shell starts; its handle follows.
pub(crate) const SHELL_REPORT: &str = "Shell completion: ";
/// Session servers a user may share after an agent started them (by comm).
const SHARED_SERVERS: &[&str] = &[
    "tmux",
    "tmux: server",
    "screen",
    "SCREEN",
    "emacs",
    "catatonit",
    "dbus-daemon",
    "gpg-agent",
    "ssh-agent",
    "systemd",
];

/// (pid, start ticks): survives pid reuse, unlike a bare pid.
type Identity = (u32, u64);

static INSTANCES: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, String>>> =
    std::sync::LazyLock::new(Default::default);

/// One live process attributed to an agent.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentProcess {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
    pub age_secs: u64,
    pub cpu_percent: f64,
    pub kept: bool,
    #[serde(skip)]
    pub pgrp: u32,
    #[serde(skip)]
    start: u64,
}

/// A shell session this runtime still knows.
pub struct Shell {
    pub handle: String,
    pub leader: Option<u32>,
    pub running: bool,
    /// The agent holds its handle: the shell outlived its `bash` call.
    pub managed: bool,
}

/// Which of an agent's processes a reap targets.
#[derive(Debug, Clone)]
pub enum Scope {
    All,
    Unkept,
    /// These pids and their attributed descendants.
    Trees(Vec<u32>),
}

/// Whether this platform can attribute processes at all.
pub fn supported() -> bool {
    cfg!(target_os = "linux")
}

/// This database's instance id, resolved once per pool (at startup) and then
/// served from memory. Regenerated when the database file moves, so a copied
/// database never claims the original's processes.
pub async fn instance(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    let key = pool_key(pool);
    let cached = key
        .as_ref()
        .and_then(|key| INSTANCES.lock().unwrap().get(key).cloned());
    if let Some(id) = cached {
        return Ok(id);
    }
    let file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(pool)
            .await?;
    let path = std::fs::canonicalize(&file)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(file);
    let parse = |raw: &str| {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        Some((
            value["id"].as_str()?.to_owned(),
            value["path"].as_str()?.to_owned(),
        ))
    };
    let stored = db::get_setting(pool, INSTANCE_KEY).await?;
    if let Some((id, stored_path)) = stored.as_deref().and_then(parse) {
        if stored_path == path {
            return Ok(remember(key, id));
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let fresh = serde_json::json!({"id": id, "path": path}).to_string();
    // Compare-and-set: concurrent first calls converge on one id.
    let write = match &stored {
        None => sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES (?, ?)")
            .bind(INSTANCE_KEY)
            .bind(&fresh),
        Some(old) => sqlx::query("UPDATE settings SET value = ? WHERE key = ? AND value = ?")
            .bind(&fresh)
            .bind(INSTANCE_KEY)
            .bind(old.as_str()),
    };
    write.execute(pool).await?;
    let current = db::get_setting(pool, INSTANCE_KEY).await?.unwrap_or(fresh);
    Ok(remember(key, parse(&current).map_or(id, |(id, _)| id)))
}

/// The pool's configured file. sqlx names `sqlite::memory:` databases uniquely,
/// but a bare `:memory:` names no single database, so it is never cached.
fn pool_key(pool: &SqlitePool) -> Option<PathBuf> {
    let file = pool.connect_options().get_filename().to_path_buf();
    (file.as_os_str() != ":memory:").then_some(file)
}

fn remember(key: Option<PathBuf>, id: String) -> String {
    if let Some(key) = key {
        INSTANCES.lock().unwrap().insert(key, id.clone());
    }
    id
}

/// The `OWNER_ENV` value for `agent_id` in this database.
pub async fn marker(pool: &SqlitePool, agent_id: &str) -> Result<String, sqlx::Error> {
    Ok(format!("{}/{agent_id}", instance(pool).await?))
}

/// `marker` without I/O; `None` until `instance` resolved this pool.
pub fn cached_marker(pool: &SqlitePool, agent_id: &str) -> Option<String> {
    let key = pool_key(pool)?;
    let instances = INSTANCES.lock().unwrap();
    Some(format!("{}/{agent_id}", instances.get(&key)?))
}

#[derive(Debug, Clone)]
enum Env {
    Unreadable,
    Readable {
        marker: Option<String>,
        display: bool,
    },
}

#[derive(Debug, Clone)]
struct Proc {
    ppid: u32,
    pgrp: u32,
    tty: i64,
    start: u64,
    zombie: bool,
    cpu_ticks: u64,
    shared_server: bool,
    env: Env,
}

impl Proc {
    fn own_marker(&self) -> Option<&str> {
        match &self.env {
            Env::Readable {
                marker: Some(marker),
                ..
            } => Some(marker),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    procs: HashMap<u32, Proc>,
    owners: HashMap<u32, String>,
}

impl Snapshot {
    fn take(instance: &str) -> Self {
        let procs = scan();
        let runtime_tty = procs.get(&std::process::id()).map_or(0, |p| p.tty);
        let stops = runtime_lineage(&procs);
        let owners = attribute(&procs, &stops, instance, runtime_tty);
        Self { procs, owners }
    }

    fn owned_by<'a>(&'a self, agent_id: &'a str) -> impl Iterator<Item = u32> + 'a {
        self.owners
            .iter()
            .filter(move |(pid, owner)| {
                owner.as_str() == agent_id && self.procs.get(pid).is_some_and(|p| !p.zombie)
            })
            .map(|(pid, _)| *pid)
    }

    /// True when `pid` or an ancestor owned by the same agent satisfies `hit`.
    fn in_tree(&self, pid: u32, agent_id: &str, hit: &dyn Fn(u32, u64) -> bool) -> bool {
        let mut cur = pid;
        for _ in 0..4096 {
            let Some(proc) = self.procs.get(&cur) else {
                return false;
            };
            if self.owners.get(&cur).map(String::as_str) != Some(agent_id) {
                return false;
            }
            if hit(cur, proc.start) {
                return true;
            }
            cur = proc.ppid;
        }
        false
    }

    fn select(&self, agent_id: &str, scope: &Scope, kept: &HashSet<Identity>) -> Vec<Identity> {
        let mut out: Vec<Identity> = self
            .owned_by(agent_id)
            .filter(|pid| match scope {
                Scope::All => true,
                Scope::Unkept => !self.in_tree(*pid, agent_id, &|p, s| kept.contains(&(p, s))),
                Scope::Trees(roots) => self.in_tree(*pid, agent_id, &|p, _| roots.contains(&p)),
            })
            .map(|pid| (pid, self.procs[&pid].start))
            .collect();
        out.sort_unstable();
        out
    }
}

/// The runtime and its ancestors are never attributed, even when the runtime
/// itself was launched from a marked shell.
fn runtime_lineage(procs: &HashMap<u32, Proc>) -> HashSet<u32> {
    let mut stops = HashSet::from([0, 1]);
    let mut cur = std::process::id();
    while stops.insert(cur) {
        match procs.get(&cur) {
            Some(proc) => cur = proc.ppid,
            None => break,
        }
    }
    stops
}

/// Never ours to reap: its own terminal, a GUI, or a shared session server.
fn interactive(proc: &Proc, runtime_tty: i64) -> bool {
    (proc.tty != 0 && proc.tty != runtime_tty)
        || proc.shared_server
        || matches!(proc.env, Env::Readable { display: true, .. })
}

fn attribute(
    procs: &HashMap<u32, Proc>,
    stops: &HashSet<u32>,
    instance: &str,
    runtime_tty: i64,
) -> HashMap<u32, String> {
    let prefix = format!("{instance}/");
    let mut memo: HashMap<u32, Option<String>> = HashMap::new();
    for &pid in procs.keys() {
        let mut chain = Vec::new();
        let mut cur = pid;
        let owner = loop {
            if let Some(known) = memo.get(&cur) {
                break known.clone();
            }
            if stops.contains(&cur) || chain.len() > 4096 {
                break None;
            }
            let Some(proc) = procs.get(&cur) else {
                break None;
            };
            chain.push(cur);
            if interactive(proc, runtime_tty) {
                break None;
            }
            match &proc.env {
                Env::Unreadable => cur = proc.ppid,
                Env::Readable { marker, .. } => {
                    break marker
                        .as_deref()
                        .and_then(|m| m.strip_prefix(&prefix))
                        .map(str::to_owned);
                }
            }
        };
        for link in chain {
            memo.insert(link, owner.clone());
        }
    }
    let mut owners: HashMap<u32, String> = memo
        .into_iter()
        .filter_map(|(pid, owner)| Some((pid, owner?)))
        .collect();
    let kids = children(procs);
    let interactive_roots = procs
        .iter()
        .filter(|(_, proc)| proc.own_marker().is_some() && interactive(proc, runtime_tty))
        .map(|(pid, _)| *pid);
    // Whatever an agent-started server or GUI spawns inherits its marker.
    for host in shared_hosts(procs, &kids, runtime_tty)
        .into_iter()
        .chain(interactive_roots)
    {
        for pid in subtree(&kids, host) {
            owners.remove(&pid);
        }
    }
    owners
}

fn children(procs: &HashMap<u32, Proc>) -> HashMap<u32, Vec<u32>> {
    let mut out: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, proc) in procs {
        if proc.ppid != pid {
            out.entry(proc.ppid).or_default().push(pid);
        }
    }
    out
}

fn subtree(kids: &HashMap<u32, Vec<u32>>, root: u32) -> Vec<u32> {
    let mut seen = HashSet::from([root]);
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        for &child in kids.get(&pid).into_iter().flatten() {
            if seen.insert(child) {
                stack.push(child);
            }
        }
    }
    seen.into_iter().collect()
}

/// Marked processes with a readable descendant that is unmarked, marked for
/// someone else, or interactive: something else now lives under them.
fn shared_hosts(
    procs: &HashMap<u32, Proc>,
    kids: &HashMap<u32, Vec<u32>>,
    runtime_tty: i64,
) -> Vec<u32> {
    let mut hosts = Vec::new();
    for (&pid, proc) in procs {
        let Some(own) = proc.own_marker() else {
            continue;
        };
        let hosting = subtree(kids, pid).into_iter().any(|child| {
            let Some(desc) = procs.get(&child).filter(|_| child != pid) else {
                return false;
            };
            let foreign = match &desc.env {
                Env::Unreadable => false,
                Env::Readable { marker, .. } => marker.as_deref() != Some(own),
            };
            !desc.zombie && (foreign || interactive(desc, runtime_tty))
        });
        if hosting {
            hosts.push(pid);
        }
    }
    hosts
}

/// Empty where procfs is absent, which makes every operation a no-op.
fn scan() -> HashMap<u32, Proc> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return HashMap::new();
    };
    dir.filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = read_stat(pid)?;
            let env = read_env(pid);
            let shared_server = matches!(
                env,
                Env::Readable {
                    marker: Some(_),
                    ..
                }
            ) && std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|comm| SHARED_SERVERS.contains(&comm.trim()));
            Some((
                pid,
                Proc {
                    ppid: stat.ppid,
                    pgrp: stat.pgrp,
                    tty: stat.tty,
                    start: stat.start,
                    zombie: stat.zombie,
                    cpu_ticks: stat.cpu_ticks,
                    shared_server,
                    env,
                },
            ))
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct Stat {
    zombie: bool,
    ppid: u32,
    pgrp: u32,
    tty: i64,
    cpu_ticks: u64,
    start: u64,
}

fn read_stat(pid: u32) -> Option<Stat> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(stat: &str) -> Option<Stat> {
    // comm may contain spaces and parens; fields resume after the last ')'.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    let num = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some(Stat {
        zombie: matches!(*fields.first()?, "Z" | "X"),
        ppid: num(1)? as u32,
        pgrp: num(2)? as u32,
        tty: fields.get(4)?.parse().ok()?,
        cpu_ticks: num(11)? + num(12)?,
        start: num(19)?,
    })
}

fn read_env(pid: u32) -> Env {
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return Env::Unreadable;
    };
    let prefix = format!("{OWNER_ENV}=");
    let mut marker = None;
    let mut display = false;
    for entry in environ.split(|byte| *byte == 0) {
        if let Some(value) = entry.strip_prefix(prefix.as_bytes()) {
            marker = Some(String::from_utf8_lossy(value).into_owned());
        } else if entry.starts_with(b"DISPLAY=") || entry.starts_with(b"WAYLAND_DISPLAY=") {
            display = true;
        }
    }
    Env::Readable { marker, display }
}

fn command_line(pid: u32) -> String {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let joined = raw
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|comm| format!("[{}]", comm.trim()))
            .unwrap_or_default()
    } else {
        crate::util::truncate(&joined, COMMAND_CHARS)
    }
}

fn clock() -> (f64, f64) {
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0);
    (ticks, uptime)
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(%error, "agent process scan failed");
            None
        }
    }
}

fn kept_key(agent_id: &str) -> String {
    format!("{KEPT_PREFIX}{agent_id}")
}

async fn load_kept(pool: &SqlitePool, agent_id: &str) -> HashSet<Identity> {
    db::get_setting(pool, &kept_key(agent_id))
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Identity>>(&raw).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

async fn store_kept(
    pool: &SqlitePool,
    agent_id: &str,
    kept: &HashSet<Identity>,
) -> Result<(), sqlx::Error> {
    if kept.is_empty() {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(kept_key(agent_id))
            .execute(pool)
            .await
            .map(drop)
    } else {
        let mut rows: Vec<Identity> = kept.iter().copied().collect();
        rows.sort_unstable();
        let value = serde_json::to_string(&rows).unwrap_or_default();
        db::set_setting(pool, &kept_key(agent_id), &value).await
    }
}

/// The agent's live attributed processes, lowest pid first.
pub async fn list(pool: &SqlitePool, agent_id: &str) -> Vec<AgentProcess> {
    let Ok(instance) = instance(pool).await else {
        return Vec::new();
    };
    let kept = load_kept(pool, agent_id).await;
    let owner = agent_id.to_owned();
    let flags = kept.clone();
    let scanned = blocking(move || {
        let snapshot = Snapshot::take(&instance);
        let (ticks, uptime) = clock();
        let mut out: Vec<AgentProcess> = snapshot
            .owned_by(&owner)
            .map(|pid| {
                let proc = &snapshot.procs[&pid];
                let age = (uptime - proc.start as f64 / ticks).max(0.0);
                let cpu = proc.cpu_ticks as f64 / ticks;
                AgentProcess {
                    pid,
                    ppid: proc.ppid,
                    pgrp: proc.pgrp,
                    command: command_line(pid),
                    age_secs: age as u64,
                    cpu_percent: if age > 0.0 {
                        (cpu / age * 1000.0).round() / 10.0
                    } else {
                        0.0
                    },
                    kept: snapshot.in_tree(pid, &owner, &|p, s| flags.contains(&(p, s))),
                    start: proc.start,
                }
            })
            .collect();
        out.sort_by_key(|p| p.pid);
        let still: HashSet<Identity> = flags.into_iter().filter(|id| alive(*id)).collect();
        (out, still)
    })
    .await;
    let Some((listed, still)) = scanned else {
        return Vec::new();
    };
    // Flag each live kept-tree member: it stays kept if its ancestor exits.
    // Only death clears a flag, never a process briefly unattributed.
    let mut fresh = still;
    fresh.extend(listed.iter().filter(|p| p.kept).map(|p| (p.pid, p.start)));
    if fresh != kept {
        if let Err(error) = store_kept(pool, agent_id, &fresh).await {
            tracing::warn!(%error, "could not refresh kept process flags");
        }
    }
    listed
}

/// Marks (keep=true) or unmarks processes; a kept process spares its
/// descendants too. Returns pids not attributed to the agent.
pub async fn set_kept(
    pool: &SqlitePool,
    agent_id: &str,
    pids: &[u32],
    keep: bool,
) -> Result<Vec<u32>, sqlx::Error> {
    let live = list(pool, agent_id).await;
    let mut kept = load_kept(pool, agent_id).await;
    let mut unknown = Vec::new();
    for pid in pids {
        match live.iter().find(|p| p.pid == *pid) {
            Some(p) if keep => {
                kept.insert((p.pid, p.start));
            }
            Some(p) => {
                let tree = descendants(&live, p.pid);
                kept.retain(|id| !tree.contains(id));
            }
            None => unknown.push(*pid),
        }
    }
    store_kept(pool, agent_id, &kept).await?;
    if keep {
        list(pool, agent_id).await;
    }
    Ok(unknown)
}

/// `root` and its listed descendants.
fn descendants(live: &[AgentProcess], root: u32) -> HashSet<Identity> {
    let mut tree = HashSet::new();
    let mut frontier = vec![root];
    while let Some(pid) = frontier.pop() {
        let Some(p) = live.iter().find(|p| p.pid == pid) else {
            continue;
        };
        if tree.insert((p.pid, p.start)) {
            frontier.extend(live.iter().filter(|c| c.ppid == pid).map(|c| c.pid));
        }
    }
    tree
}

fn alive((pid, start): Identity) -> bool {
    read_stat(pid).is_some_and(|stat| !stat.zombie && stat.start == start)
}

/// Signals through a pidfd opened before the identity check, so the check
/// cannot race pid reuse; falls back to kill(2) where pidfds are missing.
fn signal(targets: &[Identity], sig: i32) {
    #[cfg(target_os = "linux")]
    for &(pid, start) in targets {
        // SAFETY: plain syscalls on an fd this loop owns and closes.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd >= 0 {
            if alive((pid, start)) {
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd as libc::c_int,
                        sig,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    )
                };
            }
            unsafe { libc::close(fd as libc::c_int) };
        } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
            && alive((pid, start))
        {
            unsafe { libc::kill(pid as libc::pid_t, sig) };
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (targets, sig);
}

/// Agent state a guarded reap requires to still hold before SIGKILL.
#[derive(Debug, Clone)]
pub(crate) struct Guard {
    pub status: AgentStatus,
    pub last_activity: i64,
}

async fn guard_holds(pool: &SqlitePool, agent_id: &str, guard: Option<&Guard>) -> bool {
    let Some(guard) = guard else {
        return true;
    };
    matches!(
        db::get_agent(pool, agent_id).await,
        Ok(Some(agent))
            if agent.status == guard.status && agent.last_activity == guard.last_activity
    )
}

/// SIGTERM the selection, then SIGKILL survivors and anything newly forked
/// after the grace. Returns how many processes were initially targeted.
pub async fn reap(pool: &SqlitePool, agent_id: &str, scope: Scope) -> usize {
    reap_with(pool, agent_id, scope, TERM_GRACE, None).await
}

pub(crate) async fn reap_with(
    pool: &SqlitePool,
    agent_id: &str,
    scope: Scope,
    grace: Duration,
    guard: Option<Guard>,
) -> usize {
    let Ok(instance) = instance(pool).await else {
        return 0;
    };
    let kept = load_kept(pool, agent_id).await;
    let select = {
        let agent_id = agent_id.to_owned();
        move || Snapshot::take(&instance).select(&agent_id, &scope, &kept)
    };
    let Some(first) = blocking(select.clone()).await else {
        return 0;
    };
    if first.is_empty() || !guard_holds(pool, agent_id, guard.as_ref()).await {
        return 0;
    }
    signal(&first, libc::SIGTERM);
    let deadline = tokio::time::Instant::now() + grace;
    let survivors = loop {
        tokio::time::sleep(POLL).await;
        let initial = first.clone();
        let again = select.clone();
        let remaining = blocking(move || {
            let mut left: Vec<Identity> = initial.into_iter().filter(|id| alive(*id)).collect();
            for id in again() {
                if !left.contains(&id) {
                    left.push(id);
                }
            }
            left
        })
        .await
        .unwrap_or_default();
        if remaining.is_empty() || tokio::time::Instant::now() >= deadline {
            break remaining;
        }
    };
    if !survivors.is_empty() {
        if !guard_holds(pool, agent_id, guard.as_ref()).await {
            tracing::info!(agent_id, "agent woke during reap; SIGKILL skipped");
            return first.len();
        }
        signal(&survivors, libc::SIGKILL);
        // Bounded: termination removes the workspace only after this returns.
        for _ in 0..40 {
            let pending = survivors.clone();
            let any_alive = blocking(move || pending.into_iter().any(alive)).await;
            if any_alive != Some(true) {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    }
    tracing::info!(
        agent_id,
        count = first.len(),
        "reaped agent background processes"
    );
    first.len()
}

/// Agent termination: everything goes, kept or not.
pub async fn reap_terminated(pool: &SqlitePool, agent_id: &str) -> usize {
    let count = reap(pool, agent_id, Scope::All).await;
    if let Err(error) = store_kept(pool, agent_id, &HashSet::new()).await {
        tracing::warn!(%error, "could not clear kept process flags");
    }
    forget_shells(pool, agent_id, "").await;
    count
}

fn shell_key(agent_id: &str, handle: &str) -> String {
    format!("{SHELL_PREFIX}{agent_id}:{handle}")
}

/// Remembers, beyond this runtime's life, that the agent holds a handle.
pub(crate) async fn remember_shell(pool: &SqlitePool, agent_id: &str, handle: &str) {
    if let Err(error) = db::set_setting(pool, &shell_key(agent_id, handle), "").await {
        tracing::warn!(%error, "a restart will not report this shell as lost");
    }
}

/// Forgets the handles that start with `handle`; an empty one names them all.
async fn forget_shells(pool: &SqlitePool, agent_id: &str, handle: &str) {
    let forgotten = sqlx::query("DELETE FROM settings WHERE key BETWEEN ?1 AND ?1 || '~'")
        .bind(shell_key(agent_id, handle))
        .execute(pool);
    if let Err(error) = forgotten.await {
        tracing::warn!(%error, "could not clear shell handles");
    }
}

/// Handles the agent was given, each with whether its completion was reported.
async fn given_shells(pool: &SqlitePool, agent_id: &str) -> Vec<(String, bool)> {
    let prefix = shell_key(agent_id, "");
    let given = sqlx::query_as(
        "SELECT substr(key, ?1), EXISTS (SELECT 1 FROM messages WHERE to_agent = ?2
           AND payload LIKE ?4 || substr(key, ?1) || '%')
         FROM settings WHERE key BETWEEN ?3 AND ?3 || '~' ORDER BY key",
    )
    .bind(prefix.len() as i64 + 1)
    .bind(agent_id)
    .bind(&prefix)
    .bind(SHELL_REPORT);
    given.fetch_all(pool).await.unwrap_or_default()
}

/// Handles that ended without a report, as in a crash, and are not in `told`.
async fn lost_shells(
    pool: &SqlitePool,
    agent_id: &str,
    shells: &[Shell],
    told: &str,
) -> Vec<String> {
    let mut lost = Vec::new();
    for (handle, reported) in given_shells(pool, agent_id).await {
        if shells.iter().any(|shell| shell.handle == handle) {
            continue;
        }
        if reported || told.contains(&handle) {
            forget_shells(pool, agent_id, &handle).await;
        } else {
            lost.push(handle);
        }
    }
    lost
}

/// One compact per-turn line naming the agent's live background processes.
pub fn format_note(processes: &[AgentProcess], idle_secs: u64) -> Option<String> {
    if processes.is_empty() {
        return None;
    }
    let mut shown: Vec<String> = processes
        .iter()
        .take(NOTE_ENTRIES)
        .map(|p| {
            let command = crate::prefix::notice::quoted(&p.command, 40);
            let kept = if p.kept { " (kept)" } else { "" };
            format!("{} `{command}`{kept}", p.pid)
        })
        .collect();
    if processes.len() > NOTE_ENTRIES {
        shown.push(format!("+{} more", processes.len() - NOTE_ENTRIES));
    }
    let idle = if idle_secs > 0 {
        format!("unkept ones stop after {} min idle", idle_secs.div_ceil(60))
    } else {
        "all stop when you are terminated".to_owned()
    };
    Some(format!(
        "{NOTE_PREFIX} still running ({}): {}. Stop leftovers with `processes`; {idle}.",
        processes.len(),
        shown.join(", ")
    ))
}

/// The note for this turn; a running shell is named by handle, not by pid.
async fn turn_note(
    pool: &SqlitePool,
    agent_id: &str,
    shells: &[Shell],
    idle_secs: u64,
) -> Option<String> {
    let running = || shells.iter().filter(|shell| shell.running);
    let mut processes = list(pool, agent_id).await;
    processes.retain(|p| !running().any(|shell| shell.leader == Some(p.pgrp)));
    let note = format_note(&processes, idle_secs);
    let held = running().filter(|shell| shell.managed);
    let handles: Vec<&str> = held.map(|shell| shell.handle.as_str()).collect();
    if handles.is_empty() {
        return note;
    }
    let note = note.unwrap_or_else(|| format!("{NOTE_PREFIX} are all shell sessions."));
    Some(format!(
        "{note} Running shell handles: {}.",
        handles.join(", ")
    ))
}

/// The note to persist this turn, or `None` when nothing changed since the
/// agent's last persisted note.
pub async fn changed_note(
    pool: &SqlitePool,
    agent_id: &str,
    shells: &[Shell],
    idle_secs: u64,
) -> Option<String> {
    let last = last_note(pool, agent_id).await;
    let last = last.as_deref().map_or(NOTE_EXITED, untagged);
    let (last, told) = last.split_once(NOTE_LOST).unwrap_or((last, ""));
    let lost = lost_shells(pool, agent_id, shells, told).await;
    let mut note = turn_note(pool, agent_id, shells, idle_secs)
        .await
        .unwrap_or_else(|| NOTE_EXITED.to_owned());
    if lost.is_empty() && note == last {
        return None;
    }
    if !lost.is_empty() {
        note.push_str(&format!("{NOTE_LOST}{}.", lost.join(", ")));
    }
    Some(note)
}

/// Older versions stored the tag that a notice is sent with.
fn untagged(note: &str) -> &str {
    note.trim_start_matches("[runtime] ")
}

/// Whether `text` is a process note, alone or as a coalesced part.
pub fn is_note_text(text: &str) -> bool {
    untagged(text).starts_with(NOTE_PREFIX)
}

/// Read from history so a revert or compaction that drops it re-notes. A copy
/// has none of its own above the row that says it starts afresh.
async fn last_note(pool: &SqlitePool, agent_id: &str) -> Option<String> {
    let json: String = sqlx::query_scalar(
        "SELECT message_json FROM agent_history
         WHERE agent_id = ? AND from_label = 'system' AND message_id IS NULL
           AND (message_json LIKE '%' || ? || '%' OR message_json LIKE '%' || ? || '%')
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(agent_id)
    .bind(NOTE_PREFIX)
    .bind(crate::fork_guidance::FRESH_START)
    .fetch_optional(pool)
    .await
    .ok()??;
    let message: genai::chat::ChatMessage = serde_json::from_str(&json).ok()?;
    let text = message.content.joined_texts()?;
    text.contains(NOTE_PREFIX).then_some(text)
}

/// Owners in this instance with at least one live attributed process.
async fn live_owners(instance: String) -> Vec<String> {
    blocking(move || {
        let snapshot = Snapshot::take(&instance);
        let mut owners: Vec<String> = snapshot
            .owners
            .iter()
            .filter(|(pid, _)| snapshot.procs.get(pid).is_some_and(|p| !p.zombie))
            .map(|(_, owner)| owner.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        owners.sort();
        owners
    })
    .await
    .unwrap_or_default()
}

async fn awaiting_work(pool: &SqlitePool, agent_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM callbacks WHERE sender_kind = 'agent' AND sender_id = ?1 AND status = 'pending')
             OR EXISTS (SELECT 1 FROM messages WHERE to_agent = ?1 AND processed = 0)",
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await
    .unwrap_or(true)
}

/// Reaps processes of terminated or deleted agents, and unkept ones of agents
/// idle for `idle_secs` (0 disables) since `started_at` or later activity. A
/// pending ask or inbox is not idle. Returns (agent id, processes reaped).
pub async fn sweep(
    pool: &SqlitePool,
    now: i64,
    started_at: i64,
    idle_secs: u64,
) -> Vec<(String, usize)> {
    let Ok(instance) = instance(pool).await else {
        return Vec::new();
    };
    let mut reaped = Vec::new();
    for owner in live_owners(instance).await {
        let agent = match db::get_agent(pool, &owner).await {
            Ok(Some(agent)) => agent,
            // This instance's marker without a row: the agent was deleted.
            Ok(None) => {
                let count = reap_terminated(pool, &owner).await;
                if count > 0 {
                    reaped.push((owner, count));
                }
                continue;
            }
            Err(_) => continue,
        };
        if agent.status != AgentStatus::Terminated && !load_kept(pool, &owner).await.is_empty() {
            list(pool, &owner).await;
        }
        let idle_since = agent.last_activity.max(started_at);
        let count = match agent.status {
            AgentStatus::Terminated => reap_terminated(pool, &owner).await,
            AgentStatus::Idle | AgentStatus::Errored
                if idle_secs > 0
                    && now.saturating_sub(idle_since) >= idle_secs as i64
                    && !awaiting_work(pool, &owner).await =>
            {
                let guard = Guard {
                    status: agent.status,
                    last_activity: agent.last_activity,
                };
                reap_with(pool, &owner, Scope::Unkept, TERM_GRACE, Some(guard)).await
            }
            _ => continue,
        };
        if count > 0 {
            reaped.push((owner, count));
        }
    }
    reaped
}

#[cfg(test)]
#[path = "agent_processes/tests.rs"]
mod tests;
