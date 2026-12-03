//! Agent background-process attribution and reaping through real bash calls.
#![cfg(target_os = "linux")]
mod common;
use saturn::{
    agent_processes,
    config::Config,
    tools::{execute_tool, ToolContext, ToolResult},
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{collections::HashMap, time::Duration};
use tokio::sync::broadcast;

async fn call(
    pool: &SqlitePool,
    config: &Config,
    agent_id: &str,
    tool: &str,
    args: Value,
) -> ToolResult {
    agent_processes::instance(pool).await.unwrap();
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel(32).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: ".",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &saturn::credentials::CredentialKey::from_secret("synthetic-test-key"),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &Default::default(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, tool, &args).await
}

fn ok(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(v) => v,
        ToolResult::Error(e) => panic!("{e}"),
        _ => panic!("unexpected binary"),
    }
}

fn config() -> Config {
    let mut c = Config::default();
    c.tools.bash.yield_ms = 5_000;
    c.tools.bash.rtk.enabled = false;
    c.workspace.enabled = false;
    c
}

async fn agent(pool: &SqlitePool, title: &str) -> String {
    common::create_test_agent(pool, title, None).await.id
}

/// Runs `command` (which must print one pid) through the agent's bash tool.
async fn background(pool: &SqlitePool, c: &Config, owner: &str, command: &str) -> u32 {
    let out = ok(call(pool, c, owner, "bash", json!({ "command": command })).await);
    assert_eq!(out["exit_code"], 0, "{out}");
    out["stdout"]
        .as_str()
        .unwrap()
        .trim()
        .parse()
        .expect("pid on stdout")
}

async fn sleeper(pool: &SqlitePool, c: &Config, owner: &str) -> u32 {
    background(pool, c, owner, "sleep 300 >/dev/null 2>&1 & echo $!").await
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit_once(')')
            .unwrap()
            .1
            .trim_start()
            .starts_with('Z')
    })
}

async fn dead(pid: u32) -> bool {
    for _ in 0..100 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

fn kill(pid: u32) {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

async fn listed(pool: &SqlitePool, c: &Config, owner: &str) -> Vec<Value> {
    ok(call(pool, c, owner, "processes", json!({"action": "list"})).await)["processes"]
        .as_array()
        .unwrap()
        .clone()
}

fn pids(list: &[Value]) -> Vec<u64> {
    list.iter().map(|p| p["pid"].as_u64().unwrap()).collect()
}

async fn terminate(pool: &SqlitePool, c: &Config, id: &str) {
    saturn::lifecycle::terminate(
        pool,
        &broadcast::channel(32).0,
        &c.workspace,
        &Default::default(),
        id,
        "forced",
    )
    .await
    .unwrap();
}

async fn make_idle_since(pool: &SqlitePool, id: &str, secs_ago: i64) {
    let at = chrono::Utc::now().timestamp() - secs_ago;
    sqlx::query("UPDATE agents SET status = 'idle', last_activity = ? WHERE id = ?")
        .bind(at)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// Kills every pid a test started, even when an assertion fails first.
#[derive(Default)]
struct Started(Vec<u32>);
impl Started {
    fn add(&mut self, pid: u32) -> u32 {
        self.0.push(pid);
        pid
    }
}
impl Drop for Started {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if alive(pid) {
                kill(pid);
            }
        }
    }
}

const FROM_EPOCH: i64 = 0;

/// sqlx names each `sqlite::memory:` database uniquely, so each test is its
/// own instance; tests running in parallel never see each other's processes.
async fn mem_pool() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    saturn::db::run_migrations(&pool).await.unwrap();
    pool
}

async fn file_pool(path: &std::path::Path) -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    saturn::db::run_migrations(&pool).await.unwrap();
    pool
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn wait_listed(
    pool: &SqlitePool,
    c: &Config,
    owner: &str,
    found: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    for _ in 0..100 {
        let list = listed(pool, c, owner).await;
        if found(&list) {
            return list;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "expected processes never listed: {:?}",
        listed(pool, c, owner).await
    );
}

#[tokio::test]
async fn backgrounded_sleep_is_listed_and_dies_on_termination() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "owner").await;
    let mut started = Started::default();
    let pid = started.add(sleeper(&pool, &c, &owner).await);
    let list = listed(&pool, &c, &owner).await;
    let entry = list.iter().find(|p| p["pid"] == pid).expect("sleep listed");
    assert!(entry["command"].as_str().unwrap().contains("sleep 300"));
    assert_eq!(entry["kept"], false);
    assert!(entry["age_secs"].is_u64() && entry["cpu_percent"].is_number());
    terminate(&pool, &c, &owner).await;
    assert!(dead(pid).await, "terminated agent's process must die");
}

#[tokio::test]
async fn idle_sweep_reaps_unkept_spares_kept_until_termination() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "idler").await;
    let mut started = Started::default();
    let doomed = started.add(sleeper(&pool, &c, &owner).await);
    let kept = started.add(
        background(
            &pool,
            &c,
            &owner,
            "bash -c 'sleep 301 & wait' >/dev/null 2>&1 & echo $!",
        )
        .await,
    );
    let list = wait_listed(&pool, &c, &owner, |l| l.iter().any(|p| p["ppid"] == kept)).await;
    let child = list.iter().find(|p| p["ppid"] == kept).unwrap()["pid"]
        .as_u64()
        .unwrap();
    started.add(child as u32);
    let res = ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"keep","pids":[kept]}),
    )
    .await);
    assert_eq!(res["kept"], true);
    let list = listed(&pool, &c, &owner).await;
    let kept_child = list.iter().find(|p| p["pid"] == child).unwrap();
    assert_eq!(kept_child["kept"], true, "keep covers descendants");

    make_idle_since(&pool, &owner, 30).await;
    assert!(agent_processes::sweep(&pool, now(), FROM_EPOCH, 60)
        .await
        .is_empty());
    assert!(alive(doomed));

    make_idle_since(&pool, &owner, 120).await;
    let reaped = agent_processes::sweep(&pool, now(), FROM_EPOCH, 60).await;
    assert!(reaped.iter().any(|(id, _)| id == &owner), "{reaped:?}");
    assert!(dead(doomed).await, "unkept process must be reaped");
    assert!(
        alive(kept) && alive(child as u32),
        "kept tree survives idle reap"
    );

    ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"unkeep","pids":[kept]}),
    )
    .await);
    assert!(!listed(&pool, &c, &owner)
        .await
        .iter()
        .any(|p| p["kept"] == true));
    ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"keep","pids":[kept]}),
    )
    .await);
    terminate(&pool, &c, &owner).await;
    assert!(dead(kept).await, "termination reaps kept processes too");
}

#[tokio::test]
async fn idle_counts_from_runtime_start_and_kept_flags_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("canvas.db");
    let c = config();
    let pool = file_pool(&path).await;
    let owner = agent(&pool, "restarted").await;
    let mut started = Started::default();
    let unkept = started.add(sleeper(&pool, &c, &owner).await);
    let kept = started.add(sleeper(&pool, &c, &owner).await);
    ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"keep","pids":[kept]}),
    )
    .await);
    make_idle_since(&pool, &owner, 7200).await;
    pool.close().await;

    let pool = file_pool(&path).await;
    let restarted_at = now() - 10;
    assert!(agent_processes::sweep(&pool, now(), restarted_at, 60)
        .await
        .is_empty());
    assert!(alive(unkept), "idle clock restarts with the runtime");
    agent_processes::sweep(&pool, restarted_at + 61, restarted_at, 60).await;
    assert!(dead(unkept).await);
    assert!(alive(kept), "kept flag read back from the database");
}

#[tokio::test]
async fn agents_waiting_on_an_ask_or_inbox_are_not_idle() {
    let pool = mem_pool().await;
    let c = config();
    let asker = agent(&pool, "asker").await;
    let busy = agent(&pool, "busy").await;
    let mut started = Started::default();
    let asking = started.add(sleeper(&pool, &c, &asker).await);
    let queued = started.add(sleeper(&pool, &c, &busy).await);
    saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(asker.clone()),
        None,
        60,
        None,
        Some("still there?"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    saturn::db::create_message(
        &pool,
        &saturn::db::MessageSender::System,
        &busy,
        saturn::db::MessageType::Standard,
        saturn::db::Urgency::Normal,
        None,
        "queued work",
        None,
        None,
    )
    .await
    .unwrap();
    make_idle_since(&pool, &asker, 7200).await;
    make_idle_since(&pool, &busy, 7200).await;
    assert!(agent_processes::sweep(&pool, now(), FROM_EPOCH, 60)
        .await
        .is_empty());
    assert!(alive(asking) && alive(queued));
}

#[tokio::test]
async fn errored_agents_are_idle_reaped_like_idle_ones() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "errored").await;
    let mut started = Started::default();
    let pid = started.add(sleeper(&pool, &c, &owner).await);
    sqlx::query("UPDATE agents SET status = 'errored', last_activity = ? WHERE id = ?")
        .bind(now() - 7200)
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
    let reaped = agent_processes::sweep(&pool, now(), FROM_EPOCH, 60).await;
    assert_eq!(reaped, vec![(owner, 1)]);
    assert!(dead(pid).await);
}

#[tokio::test]
async fn kept_status_outlives_a_kept_parent_that_exits() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "forker").await;
    let mut started = Started::default();
    let parent = started.add(
        background(
            &pool,
            &c,
            &owner,
            "bash -c 'sleep 305 & wait' >/dev/null 2>&1 & echo $!",
        )
        .await,
    );
    let list = wait_listed(&pool, &c, &owner, |l| l.iter().any(|p| p["ppid"] == parent)).await;
    let child = started.add(
        list.iter().find(|p| p["ppid"] == parent).unwrap()["pid"]
            .as_u64()
            .unwrap() as u32,
    );
    ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"keep","pids":[parent]}),
    )
    .await);
    kill(parent);
    assert!(dead(parent).await);
    make_idle_since(&pool, &owner, 7200).await;
    assert!(agent_processes::sweep(&pool, now(), FROM_EPOCH, 60)
        .await
        .is_empty());
    assert!(alive(child), "the orphaned child stays kept");
}

#[tokio::test]
async fn processes_of_a_deleted_agent_row_are_reaped() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "deleted").await;
    let mut started = Started::default();
    let pid = started.add(sleeper(&pool, &c, &owner).await);
    sqlx::query("DELETE FROM agents WHERE id = ?")
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
    agent_processes::sweep(&pool, now(), FROM_EPOCH, 0).await;
    assert!(dead(pid).await, "an orphan of this instance is reaped");
}

#[tokio::test]
async fn sweep_reaps_terminated_owner_and_ignores_unknown_owner() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "gone").await;
    let mut started = Started::default();
    let pid = started.add(sleeper(&pool, &c, &owner).await);
    sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
    let other_db = mem_pool().await;
    assert!(agent_processes::sweep(&other_db, i64::MAX, FROM_EPOCH, 1)
        .await
        .is_empty());
    assert!(
        alive(pid),
        "an owner unknown to this database is never touched"
    );
    agent_processes::sweep(&pool, now(), FROM_EPOCH, 0).await;
    assert!(dead(pid).await);
}

#[tokio::test]
async fn copied_database_never_reaps_the_originals_agents() {
    let dir = tempfile::tempdir().unwrap();
    let c = config();
    let live = file_pool(&dir.path().join("live.db")).await;
    let owner = agent(&live, "live").await;
    let mut started = Started::default();
    let pid = started.add(sleeper(&live, &c, &owner).await);
    let original = agent_processes::instance(&live).await.unwrap();
    live.close().await;
    std::fs::copy(dir.path().join("live.db"), dir.path().join("copy.db")).unwrap();
    let copy = file_pool(&dir.path().join("copy.db")).await;
    assert_ne!(agent_processes::instance(&copy).await.unwrap(), original);
    sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
        .bind(&owner)
        .execute(&copy)
        .await
        .unwrap();
    assert!(agent_processes::sweep(&copy, now(), FROM_EPOCH, 1)
        .await
        .is_empty());
    assert!(listed(&copy, &c, &owner).await.is_empty());
    assert!(
        alive(pid),
        "copy must not claim the live database's processes"
    );
    let live = file_pool(&dir.path().join("live.db")).await;
    assert_eq!(agent_processes::instance(&live).await.unwrap(), original);
    assert_eq!(pids(&listed(&live, &c, &owner).await), vec![pid as u64]);
}

#[tokio::test]
async fn daemonized_double_fork_stays_attributed_and_stoppable() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "daemon").await;
    let mut started = Started::default();
    let pid = started.add(
        background(
            &pool,
            &c,
            &owner,
            "setsid sh -c 'sleep 302 >/dev/null 2>&1 & echo $!'",
        )
        .await,
    );
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let sid: u32 = fields[4].parse().unwrap();
    assert_ne!(sid, std::process::id(), "escaped into its own session");
    assert!(pids(&listed(&pool, &c, &owner).await).contains(&(pid as u64)));
    let stopped = ok(call(
        &pool,
        &c,
        &owner,
        "processes",
        json!({"action":"stop","pids":[pid]}),
    )
    .await);
    assert_eq!(stopped["stopped"], 1);
    assert!(dead(pid).await);
}

#[tokio::test]
async fn another_agents_process_is_never_listed_stopped_or_reaped() {
    let pool = mem_pool().await;
    let c = config();
    let a = agent(&pool, "a").await;
    let b = agent(&pool, "b").await;
    let mut started = Started::default();
    let mine = started.add(sleeper(&pool, &c, &a).await);
    let theirs = started.add(sleeper(&pool, &c, &b).await);
    assert!(!pids(&listed(&pool, &c, &a).await).contains(&(theirs as u64)));
    for action in ["stop", "keep"] {
        let refused = call(
            &pool,
            &c,
            &a,
            "processes",
            json!({"action":action,"pids":[theirs]}),
        )
        .await;
        assert!(matches!(refused, ToolResult::Error(ref e) if e.contains("not your")));
    }
    terminate(&pool, &c, &a).await;
    assert!(dead(mine).await);
    assert!(alive(theirs), "another agent's process must survive");
    make_idle_since(&pool, &b, 10).await;
    agent_processes::sweep(&pool, now(), FROM_EPOCH, 3600).await;
    assert!(alive(theirs));
}

#[tokio::test]
async fn processes_tool_rejects_bad_arguments() {
    let pool = mem_pool().await;
    let c = config();
    let owner = agent(&pool, "args").await;
    for args in [
        json!({"action":"explode"}),
        json!({"action":"stop"}),
        json!({"action":"stop","pids":[]}),
        json!({"action":"keep","pids":[-3]}),
    ] {
        assert!(matches!(
            call(&pool, &c, &owner, "processes", args).await,
            ToolResult::Error(_)
        ));
    }
    let empty = ok(call(&pool, &c, &owner, "processes", json!({"action":"list"})).await);
    assert_eq!(empty["processes"], json!([]));
    assert_eq!(empty["supported"], true);
    assert_eq!(empty["idle_stop_after_secs"], 1800);
}
