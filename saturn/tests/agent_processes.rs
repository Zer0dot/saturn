//! Agent background-process attribution and reaping through real bash calls.
#![cfg(target_os = "linux")]
mod common;

use common::{exec, wait_for, wait_until, ToolResultExt, ToolRig, WAIT_DEADLINE};
use saturn::agent_processes;
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::SqlitePool;
use std::sync::Mutex;

const FROM_EPOCH: i64 = 0;

/// Runs tools as agents of one database; on drop it kills every pid it
/// started, even when an assertion fails first.
struct Rig {
    tools: ToolRig,
    started: Mutex<Vec<u32>>,
}

impl Rig {
    fn new(pool: &SqlitePool) -> Self {
        let mut config = common::test_config();
        config.tools.bash.yield_ms = 5_000;
        config.tools.bash.rtk.enabled = false;
        config.workspace.enabled = false;
        Self {
            tools: ToolRig::with_config(pool, config),
            started: Mutex::default(),
        }
    }

    fn pool(&self) -> &SqlitePool {
        &self.tools.pool
    }

    async fn agent(&self, title: &str) -> String {
        common::create_test_agent(self.pool(), title, None).await.id
    }

    async fn call(&self, owner: &str, tool: &str, args: Value) -> ToolResult {
        agent_processes::instance(self.pool()).await.unwrap();
        self.tools.run(owner, tool, args).await
    }

    async fn processes(&self, owner: &str, action: &str, pid: u32) -> Value {
        let args = json!({"action": action, "pids": [pid]});
        self.call(owner, "processes", args).await.ok()
    }

    fn track(&self, pid: u32) -> u32 {
        self.started.lock().unwrap().push(pid);
        pid
    }

    /// Runs `command`, which must print one pid, through the agent's bash tool.
    async fn background(&self, owner: &str, command: &str) -> u32 {
        let out = self
            .call(owner, "bash", json!({ "command": command }))
            .await;
        let out = out.ok();
        assert_eq!(out["exit_code"], 0, "{out}");
        let pid = out["stdout"].as_str().unwrap().trim().parse();
        self.track(pid.expect("pid on stdout"))
    }

    async fn sleeper(&self, owner: &str) -> u32 {
        self.background(owner, "sleep 300 >/dev/null 2>&1 & echo $!")
            .await
    }

    /// Backgrounds a bash that waits on a `sleep <secs>` child: (parent, child).
    async fn forked(&self, owner: &str, secs: u32) -> (u32, u32) {
        let command = format!("bash -c 'sleep {secs} & wait' >/dev/null 2>&1 & echo $!");
        let parent = self.background(owner, &command).await;
        let child = wait_for("forked child listed", WAIT_DEADLINE, || async move {
            let list = self.listed(owner).await;
            let child = list.iter().find(|p| p["ppid"] == parent)?;
            Some(child["pid"].as_u64().unwrap() as u32)
        })
        .await;
        (parent, self.track(child))
    }

    async fn listed(&self, owner: &str) -> Vec<Value> {
        let list = self
            .call(owner, "processes", json!({"action": "list"}))
            .await
            .ok();
        list["processes"].as_array().unwrap().clone()
    }

    async fn pids(&self, owner: &str) -> Vec<u64> {
        let list = self.listed(owner).await;
        list.iter().map(|p| p["pid"].as_u64().unwrap()).collect()
    }

    async fn terminate(&self, id: &str) {
        common::terminate(self.pool(), &self.tools.events, id, "forced").await;
    }

    async fn make_idle_since(&self, id: &str, secs_ago: i64) {
        set_activity(self.pool(), id, "idle", now() - secs_ago).await;
    }

    async fn sweep(&self, idle_secs: u64) -> Vec<(String, usize)> {
        agent_processes::sweep(self.pool(), now(), FROM_EPOCH, idle_secs).await
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let started = self.started.get_mut().unwrap_or_else(|e| e.into_inner());
        for &pid in started.iter() {
            if alive(pid) {
                kill(pid);
            }
        }
    }
}

async fn set_activity(pool: &SqlitePool, id: &str, status: &str, at: i64) {
    let sql = "UPDATE agents SET status = ?, last_activity = ? WHERE id = ?";
    exec(pool, sql, &[status, &at.to_string(), id]).await;
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        let state = stat.rsplit_once(')').unwrap().1.trim_start();
        !state.starts_with('Z')
    })
}

async fn assert_dies(pid: u32, why: &str) {
    wait_until(why, WAIT_DEADLINE, || async move { !alive(pid) }).await;
}

fn kill(pid: u32) {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

/// A pool over `:memory:` never caches its instance id, so `bash` cannot mark
/// its children; sqlx names each `sqlite::memory:` database uniquely instead.
async fn mem_pool() -> SqlitePool {
    pool_with("sqlite::memory:".parse().unwrap()).await
}

async fn file_pool(path: &std::path::Path) -> SqlitePool {
    pool_with(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await
}

async fn pool_with(options: SqliteConnectOptions) -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    saturn::db::run_migrations(&pool).await.unwrap();
    pool
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[tokio::test]
async fn backgrounded_sleep_is_listed_and_dies_on_termination() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("owner").await;
    let pid = rig.sleeper(&owner).await;
    let list = rig.listed(&owner).await;
    let entry = list.iter().find(|p| p["pid"] == pid).expect("sleep listed");
    assert!(entry["command"].as_str().unwrap().contains("sleep 300"));
    assert_eq!(entry["kept"], false);
    assert!(entry["age_secs"].is_u64() && entry["cpu_percent"].is_number());
    rig.terminate(&owner).await;
    assert_dies(pid, "terminated agent's process must die").await;
}

#[tokio::test]
async fn idle_sweep_reaps_unkept_spares_kept_until_termination() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("idler").await;
    let doomed = rig.sleeper(&owner).await;
    let (kept, child) = rig.forked(&owner, 301).await;
    let res = rig.processes(&owner, "keep", kept).await;
    assert_eq!(res["kept"], true);
    let list = rig.listed(&owner).await;
    let kept_child = list.iter().find(|p| p["pid"] == child).unwrap();
    assert_eq!(kept_child["kept"], true, "keep covers descendants");

    rig.make_idle_since(&owner, 30).await;
    assert!(rig.sweep(60).await.is_empty());
    assert!(alive(doomed));

    rig.make_idle_since(&owner, 120).await;
    let reaped = rig.sweep(60).await;
    assert!(reaped.iter().any(|(id, _)| id == &owner), "{reaped:?}");
    assert_dies(doomed, "unkept process must be reaped").await;
    assert!(alive(kept) && alive(child), "kept tree survives idle reap");

    rig.processes(&owner, "unkeep", kept).await;
    let list = rig.listed(&owner).await;
    assert!(!list.iter().any(|p| p["kept"] == true));
    rig.processes(&owner, "keep", kept).await;
    rig.terminate(&owner).await;
    assert_dies(kept, "termination reaps kept processes too").await;
}

#[tokio::test]
async fn idle_counts_from_runtime_start_and_kept_flags_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canvas.db");
    let rig = Rig::new(&file_pool(&path).await);
    let owner = rig.agent("restarted").await;
    let unkept = rig.sleeper(&owner).await;
    let kept = rig.sleeper(&owner).await;
    rig.processes(&owner, "keep", kept).await;
    rig.make_idle_since(&owner, 7200).await;
    rig.pool().close().await;

    let pool = file_pool(&path).await;
    let restarted_at = now() - 10;
    assert!(agent_processes::sweep(&pool, now(), restarted_at, 60)
        .await
        .is_empty());
    assert!(alive(unkept), "idle clock restarts with the runtime");
    agent_processes::sweep(&pool, restarted_at + 61, restarted_at, 60).await;
    assert_dies(unkept, "idle reap after restart").await;
    assert!(alive(kept), "kept flag read back from the database");
}

#[tokio::test]
async fn agents_waiting_on_an_ask_or_inbox_are_not_idle() {
    let rig = Rig::new(&mem_pool().await);
    let asker = rig.agent("asker").await;
    let busy = rig.agent("busy").await;
    let asking = rig.sleeper(&asker).await;
    let queued = rig.sleeper(&busy).await;
    let agent_asker = saturn::db::MessageSender::Agent(asker.clone());
    common::ask_callback(rig.pool(), &agent_asker, None, 60, "still there?").await;
    common::create_test_message(rig.pool(), &busy, "queued work").await;
    rig.make_idle_since(&asker, 7200).await;
    rig.make_idle_since(&busy, 7200).await;
    assert!(rig.sweep(60).await.is_empty());
    assert!(alive(asking) && alive(queued));
}

#[tokio::test]
async fn errored_agents_are_idle_reaped_like_idle_ones() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("errored").await;
    let pid = rig.sleeper(&owner).await;
    set_activity(rig.pool(), &owner, "errored", now() - 7200).await;
    assert_eq!(rig.sweep(60).await, vec![(owner, 1)]);
    assert_dies(pid, "errored agent's process is reaped").await;
}

#[tokio::test]
async fn kept_status_outlives_a_kept_parent_that_exits() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("forker").await;
    let (parent, child) = rig.forked(&owner, 305).await;
    rig.processes(&owner, "keep", parent).await;
    kill(parent);
    assert_dies(parent, "killed kept parent").await;
    rig.make_idle_since(&owner, 7200).await;
    assert!(rig.sweep(60).await.is_empty());
    assert!(alive(child), "the orphaned child stays kept");
}

#[tokio::test]
async fn processes_of_a_deleted_agent_row_are_reaped() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("deleted").await;
    let pid = rig.sleeper(&owner).await;
    exec(rig.pool(), "DELETE FROM agents WHERE id = ?", &[&owner]).await;
    rig.sweep(0).await;
    assert_dies(pid, "an orphan of this instance is reaped").await;
}

#[tokio::test]
async fn sweep_reaps_terminated_owner_and_ignores_unknown_owner() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("gone").await;
    let pid = rig.sleeper(&owner).await;
    let sql = "UPDATE agents SET status = 'terminated' WHERE id = ?";
    exec(rig.pool(), sql, &[&owner]).await;
    let other_db = mem_pool().await;
    assert!(agent_processes::sweep(&other_db, i64::MAX, FROM_EPOCH, 1)
        .await
        .is_empty());
    assert!(
        alive(pid),
        "an owner unknown to this database is never touched"
    );
    rig.sweep(0).await;
    assert_dies(pid, "terminated owner's process is reaped").await;
}

#[tokio::test]
async fn copied_database_never_reaps_the_originals_agents() {
    let dir = tempfile::tempdir().unwrap();
    let (live_db, copy_db) = (dir.path().join("live.db"), dir.path().join("copy.db"));
    let live = Rig::new(&file_pool(&live_db).await);
    let owner = live.agent("live").await;
    let pid = live.sleeper(&owner).await;
    let original = agent_processes::instance(live.pool()).await.unwrap();
    live.pool().close().await;
    std::fs::copy(&live_db, &copy_db).unwrap();
    let copy = Rig::new(&file_pool(&copy_db).await);
    assert_ne!(
        agent_processes::instance(copy.pool()).await.unwrap(),
        original
    );
    let sql = "UPDATE agents SET status = 'terminated' WHERE id = ?";
    exec(copy.pool(), sql, &[&owner]).await;
    let swept = agent_processes::sweep(copy.pool(), now(), FROM_EPOCH, 1).await;
    assert!(swept.is_empty());
    assert!(copy.listed(&owner).await.is_empty());
    assert!(
        alive(pid),
        "copy must not claim the live database's processes"
    );
    let reopened = Rig::new(&file_pool(&live_db).await);
    let instance = agent_processes::instance(reopened.pool()).await.unwrap();
    assert_eq!(instance, original);
    assert_eq!(reopened.pids(&owner).await, vec![pid as u64]);
}

#[tokio::test]
async fn daemonized_double_fork_stays_attributed_and_stoppable() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("daemon").await;
    let command = "setsid sh -c 'sleep 302 >/dev/null 2>&1 & echo $!'";
    let pid = rig.background(&owner, command).await;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let sid: u32 = fields[4].parse().unwrap();
    assert_ne!(sid, std::process::id(), "escaped into its own session");
    assert!(rig.pids(&owner).await.contains(&(pid as u64)));
    let stopped = rig.processes(&owner, "stop", pid).await;
    assert_eq!(stopped["stopped"], 1);
    assert_dies(pid, "stopped daemon dies").await;
}

#[tokio::test]
async fn another_agents_process_is_never_listed_stopped_or_reaped() {
    let rig = Rig::new(&mem_pool().await);
    let a = rig.agent("a").await;
    let b = rig.agent("b").await;
    let mine = rig.sleeper(&a).await;
    let theirs = rig.sleeper(&b).await;
    assert!(!rig.pids(&a).await.contains(&(theirs as u64)));
    for action in ["stop", "keep"] {
        let args = json!({"action": action, "pids": [theirs]});
        let refused = rig.call(&a, "processes", args).await.err();
        assert!(refused.contains("not your"), "{action}: {refused}");
    }
    rig.terminate(&a).await;
    assert_dies(mine, "terminated agent's own process dies").await;
    assert!(alive(theirs), "another agent's process must survive");
    rig.make_idle_since(&b, 10).await;
    rig.sweep(3600).await;
    assert!(alive(theirs));
}

#[tokio::test]
async fn processes_tool_rejects_bad_arguments() {
    let rig = Rig::new(&mem_pool().await);
    let owner = rig.agent("args").await;
    for args in [
        json!({"action":"explode"}),
        json!({"action":"stop"}),
        json!({"action":"stop","pids":[]}),
        json!({"action":"keep","pids":[-3]}),
    ] {
        let result = rig.call(&owner, "processes", args.clone()).await;
        assert!(matches!(result, ToolResult::Error(_)), "{args}");
    }
    let empty = rig
        .call(&owner, "processes", json!({"action":"list"}))
        .await
        .ok();
    assert_eq!(empty["processes"], json!([]));
    assert_eq!(empty["supported"], true);
    assert_eq!(empty["idle_stop_after_secs"], 1800);
}
