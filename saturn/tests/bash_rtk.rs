mod common;

use common::{exec, wait_until, ToolResultExt, ToolRig};
use saturn::config::Config;
use saturn::db::{get_canvas_rtk_savings, CanvasRtkSavings};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

const FIND: &str = "find fixture -type f";
const HANG_FILTER: &str = "import pathlib, subprocess, time\np=subprocess.Popen(['sleep','60'])\npathlib.Path('child.pid').write_text(str(p.pid))\ntime.sleep(60)\n";

/// Runs `bash` as one agent with `ws` as its workspace and shared dir; each
/// call reads the current `config`.
struct Shell {
    config: Config,
    ws: TempDir,
    pool: SqlitePool,
}

impl Shell {
    async fn new(config: Config) -> Self {
        Self::on_pool(config, common::test_pool().await).await
    }

    async fn on_pool(config: Config, pool: SqlitePool) -> Self {
        let sql = "INSERT OR IGNORE INTO agents (id,title,last_activity,created_at) VALUES ('rtk-test','RTK test owner',0,0)";
        exec(&pool, sql, &[]).await;
        let ws = TempDir::new().unwrap();
        Self { config, ws, pool }
    }

    /// [`Shell::new`] with 100 long-named files under `fixture/`.
    async fn with_fixture(config: Config) -> Self {
        let shell = Self::new(config).await;
        shell.fixture();
        shell
    }

    fn fixture(&self) {
        std::fs::create_dir(self.path("fixture")).unwrap();
        for i in 0..100 {
            let file = format!("fixture/very_long_repeated_module_file_{i}.rs");
            std::fs::write(self.path(&file), "fixture").unwrap();
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.ws.path().join(relative)
    }

    async fn call(&self, args: Value) -> ToolResult {
        let rig = ToolRig::with_config(&self.pool, self.config.clone());
        let ws = Some(self.ws.path());
        let ctx = ToolContext {
            workspace_dir: ws,
            shared_dir: ws,
            ..rig.ctx("rtk-test")
        };
        execute_tool(&ctx, "bash", &args).await
    }

    async fn run(&self, command: &str) -> Value {
        self.call(json!({ "command": command })).await.ok()
    }

    async fn run_raw(&self, command: &str) -> Value {
        let args = json!({ "command": command, "bypass_rtk": true });
        self.call(args).await.ok()
    }

    async fn savings(&self) -> CanvasRtkSavings {
        get_canvas_rtk_savings(&self.pool).await.unwrap()
    }

    /// Every `.json` index under `.saturn-rtk/output`, with that directory.
    fn descriptors(&self) -> (PathBuf, Vec<Value>) {
        let directory = self.path(".saturn-rtk/output");
        let indexes = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap())
            .collect();
        (directory, indexes)
    }

    /// The hanging filter's `sleep` child dies promptly and no stats were written.
    async fn assert_filter_child_reaped(&self) {
        let pid = std::fs::read_to_string(self.path("child.pid")).unwrap();
        let pid: i32 = pid.parse().unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(
            stat.is_empty() || stat.contains(") Z "),
            "filter child survived: {stat}"
        );
        assert!(!self.path(".saturn-rtk/history.db").exists());
    }
}

fn real_config() -> Option<Config> {
    let executable = match std::env::var("SATURN_RTK_TEST_BIN") {
        Ok(value) => value,
        Err(_) if std::env::var_os("SATURN_REQUIRE_RTK_TEST").is_some() => {
            panic!("SATURN_RTK_TEST_BIN required")
        }
        Err(_) => {
            eprintln!("UNSUPPORTED: RTK binary not installed; real RTK proof runs in CI");
            return None;
        }
    };
    let mut config = Config::default();
    config.tools.bash.rtk.executable = executable;
    config.tools.bash.rtk.helper = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../docker/rtk/filter.py")
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    Some(config)
}

fn stdout_len(result: &Value) -> usize {
    result["stdout"].as_str().unwrap().len()
}

#[tokio::test]
async fn real_rtk_compacts_once_recovers_raw_and_persists_gain_concurrently() {
    let Some(config) = real_config() else { return };
    let shell = Shell::with_fixture(config.clone()).await;
    let raw = shell.run_raw(FIND).await;
    assert!(raw.get("rtk").is_none());
    assert!(!shell.path(".saturn-rtk").exists());
    let (one, two) = tokio::join!(shell.run(FIND), shell.run(FIND));
    for result in [one, two] {
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["stderr"], raw["stderr"]);
        assert!(result.get("rtk").is_none());
        assert!(stdout_len(&result) < stdout_len(&raw));
    }
    let savings = shell.savings().await;
    assert_eq!(savings.observations, 2);
    assert!(savings.estimated_saved_tokens > 0);
    let (directory, descriptors) = shell.descriptors();
    assert_eq!(descriptors.len(), 2);
    for index in descriptors {
        assert_eq!(index["command"], FIND);
        let original = directory.join(index["stdout"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(original).unwrap(), raw["stdout"]);
        let stderr = directory.join(index["stderr"].as_str().unwrap());
        assert_eq!(std::fs::read(stderr).unwrap(), b"");
    }

    let gain_command = format!("{} gain --format json", config.tools.bash.rtk.executable);
    let gain = shell.run(&gain_command).await;
    let gain: Value = serde_json::from_str(gain["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(gain["summary"]["total_commands"], 2);
    assert!(gain["summary"]["total_saved"].as_u64().unwrap() > 0);
    let failed = shell.run("find missing -type f").await;
    assert_eq!(failed["exit_code"], 1);
    assert!(failed["stderr"].as_str().unwrap().contains("missing"));
    assert!(failed.get("rtk").is_none());
    let gain2 = shell.run(&gain_command).await;
    let gain2: Value = serde_json::from_str(gain2["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(gain2["summary"], gain["summary"]);
}

#[tokio::test]
async fn unsupported_shell_preserves_effects_environment_cwd_and_status() {
    let shell = Shell::new(Config::default()).await;
    std::fs::create_dir(shell.path("sub")).unwrap();
    let result = shell
        .call(json!({
            "working_dir": "sub",
            "command": "printf x >> marker; printf '%s|%s|%s' \"$WS\" \"$SHARED\" \"$PWD\"; printf diagnostic >&2; exit 7"
        }))
        .await
        .ok();
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["stderr"], "diagnostic");
    let ws = shell.ws.path().display();
    assert_eq!(result["stdout"], format!("{ws}|{ws}|{ws}/sub"));
    assert_eq!(std::fs::read(shell.path("sub/marker")).unwrap(), b"x");
    assert!(result.get("rtk").is_none());
    let result = shell.run_raw("printf 'é%.0s' {1..50001}").await;
    assert_eq!(result["stdout_truncated"], true);
    assert!(result.get("stdout_original_bytes").is_none());
    assert!(result.get("rtk").is_none());
}

#[tokio::test]
async fn unavailable_and_hanging_filter_never_fail_or_rerun_original_command() {
    let mut config = Config::default();
    config.tools.bash.rtk.helper = "/missing/saturn-rtk-filter".into();
    let mut shell = Shell::with_fixture(config).await;
    let result = shell.run(FIND).await;
    assert_eq!(result["exit_code"], 0);
    assert!(result.get("rtk").is_none());
    assert!(result["stdout"].as_str().unwrap().contains("file_99.rs"));
    let helper = shell.path("hang.py");
    std::fs::write(&helper, HANG_FILTER).unwrap();
    shell.config.tools.bash.rtk.helper = helper.display().to_string();
    let result = shell
        .call(json!({"command": FIND, "timeout_ms": 300}))
        .await
        .ok();
    assert_eq!(result["exit_code"], 0);
    assert!(result.get("rtk").is_none());
    shell.assert_filter_child_reaped().await;
}

#[tokio::test]
async fn cancellation_during_filter_kills_tree_and_leaves_no_stats() {
    let mut shell = Shell::with_fixture(Config::default()).await;
    let helper = shell.path("hang.py");
    std::fs::write(&helper, HANG_FILTER).unwrap();
    shell.config.tools.bash.rtk.helper = helper.display().to_string();
    {
        let future = shell.run(FIND);
        tokio::pin!(future);
        tokio::select! {
            _ = &mut future => panic!("filter should still run"),
            _ = wait_until("filter reached", Duration::from_secs(2), || async {
                shell.path("child.pid").exists()
            }) => {}
        }
    }
    shell.assert_filter_child_reaped().await;
}

#[tokio::test]
async fn invalid_bypass_is_rejected_before_effects() {
    let shell = Shell::new(Config::default()).await;
    let args = json!({"command": "touch marker", "bypass_rtk": "true"});
    shell.call(args).await.err();
    assert!(!shell.path("marker").exists());
}

#[tokio::test]
async fn failed_accounting_preserves_successful_filtered_output() {
    let Some(config) = real_config() else { return };
    let shell = Shell::with_fixture(config).await;
    // Fail only statistics admission, not the shell owner/lifecycle database.
    let trigger = "CREATE TRIGGER synthetic_rtk_failure BEFORE INSERT ON rtk_observations BEGIN SELECT RAISE(FAIL, 'synthetic accounting failure'); END";
    exec(&shell.pool, trigger, &[]).await;
    let result = shell.run(FIND).await;
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stderr"], "");
    assert!(result.get("rtk").is_none());
    assert!(stdout_len(&result) < 5000);
    let outputs = std::fs::read_dir(shell.path(".saturn-rtk/output")).unwrap();
    assert_eq!(outputs.count(), 3);
}

#[tokio::test]
async fn accounting_is_not_loaded_from_agent_workspace_history() {
    let Some(config) = real_config() else { return };
    let shell = Shell::with_fixture(config).await;
    assert_eq!(shell.run(FIND).await["exit_code"], 0);
    let before = shell.savings().await;
    let history = shell.path(".saturn-rtk/history.db");
    let local = SqlitePool::connect(&format!("sqlite://{}", history.display()))
        .await
        .unwrap();
    let sql = "UPDATE commands SET saved_tokens = 999999999, input_tokens = 999999999";
    exec(&local, sql, &[]).await;
    assert_eq!(shell.savings().await, before);
}

#[tokio::test]
async fn originals_are_discovered_by_command_and_directory_among_multiple_calls() {
    let Some(config) = real_config() else { return };
    let shell = Shell::with_fixture(config).await;
    std::fs::create_dir(shell.path("other")).unwrap();
    for i in 0..100 {
        let file = format!("other/a_very_long_unique_original_filename_{i}.rs");
        std::fs::write(shell.path(&file), "x").unwrap();
    }
    let first_raw = shell.run_raw(FIND).await;
    let second_raw = shell.run_raw("find other -type f").await;
    let first = shell.run(FIND).await;
    let second = shell.run("find other -type f").await;
    assert_ne!(first["stdout"], first_raw["stdout"]);
    assert_ne!(second["stdout"], second_raw["stdout"]);
    let (directory, descriptors) = shell.descriptors();
    for index in &descriptors {
        let ws = shell.ws.path().display().to_string();
        assert_eq!(index["working_dir"], ws);
        assert!(index["completed_at_ns"].as_u64().unwrap() > 0);
        let expected = match index["command"].as_str().unwrap() {
            FIND => &first_raw["stdout"],
            "find other -type f" => &second_raw["stdout"],
            unexpected => panic!("unexpected command {unexpected}"),
        };
        let original = directory.join(index["stdout"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(original).unwrap(), *expected);
    }
    assert_eq!(descriptors.len(), 2);
}

#[tokio::test]
async fn locked_accounting_does_not_hold_completed_bash_for_db_busy_timeout() {
    let Some(config) = real_config() else { return };
    let directory = TempDir::new().unwrap();
    let database = saturn::config::DatabaseConfig {
        path: directory.path().join("locked.db").display().to_string(),
        busy_timeout_secs: 5,
        ..Default::default()
    };
    let pool = saturn::db::create_pool(&database).await.unwrap();
    saturn::db::run_migrations(&pool).await.unwrap();
    let shell = Shell::on_pool(config, pool.clone()).await;
    shell.fixture();
    let mut lock = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let result = shell.run(FIND).await;
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stderr"], "");
    assert!(stdout_len(&result) < 5000);
    assert!(result.get("rtk").is_none());
    sqlx::query("ROLLBACK").execute(&mut *lock).await.unwrap();
    drop(lock);
    pool.close().await;
}

#[tokio::test]
async fn nonvalidated_filter_branches_leave_shared_canvas_totals_unchanged() {
    let Some(config) = real_config() else { return };
    let mut shell = Shell::with_fixture(config).await;
    let zero = shell.savings().await;
    for args in [
        json!({"command": FIND, "bypass_rtk": true}),
        json!({"command": "printf 'RTK command-owned stdout'"}),
        json!({"command": "printf 'RTK command-owned stderr' >&2; exit 1"}),
    ] {
        let result = shell.call(args.clone()).await.ok();
        assert!(result.get("rtk").is_none(), "{args}");
        assert_eq!(shell.savings().await, zero, "{args}");
    }
    shell.config.tools.bash.rtk.enabled = false;
    let result = shell.run(FIND).await;
    assert!(result["stdout"].as_str().unwrap().contains("file_99.rs"));
    assert_eq!(shell.savings().await, zero);
    shell.config.tools.bash.rtk.enabled = true;
    let helper = shell.path("fake-helper.py");
    shell.config.tools.bash.rtk.helper = helper.display().to_string();
    for response in [
        json!({"filtered":false}),
        json!({"filtered":true,"stdout":"x","key":"a".repeat(32),"input_bytes":1,"output_bytes":1,"estimated_input_tokens":999,"estimated_output_tokens":0,"estimated_saved_tokens":999}),
    ] {
        std::fs::write(&helper, format!("print({:?})", response.to_string())).unwrap();
        let result = shell.run(FIND).await;
        assert_eq!(result["exit_code"], 0, "{response}");
        assert!(result.get("rtk").is_none(), "{response}");
        let stdout = result["stdout"].as_str().unwrap();
        assert!(stdout.contains("file_99.rs"), "{response}");
        assert_eq!(shell.savings().await, zero, "{response}");
    }
    for args in [
        json!({"command":"touch marker","bypass_rtk":"true"}),
        json!({"command":"touch marker","raw":true}),
    ] {
        let message = shell.call(args).await.err();
        assert!(!message.to_lowercase().contains("rtk"), "{message}");
    }
    assert!(!shell.path("marker").exists());
    assert_eq!(shell.savings().await, zero);
}
