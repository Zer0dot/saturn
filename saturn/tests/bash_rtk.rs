#[path = "common/mod.rs"]
mod common;

use saturn::config::Config;
use saturn::events::SystemEvent;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::sync::broadcast;

async fn ensure_shell_owner(pool: &sqlx::SqlitePool) {
    if saturn::db::get_agent(pool, "rtk-test")
        .await
        .unwrap()
        .is_none()
    {
        sqlx::query("INSERT OR IGNORE INTO agents (id,title,last_activity,created_at) VALUES ('rtk-test','RTK test owner',0,0)").execute(pool).await.unwrap();
    }
}

async fn bash(config: &Config, workspace: &Path, args: Value) -> ToolResult {
    let pool = common::test_pool().await;
    bash_with_pool(config, workspace, args, &pool).await
}

async fn bash_with_pool(
    config: &Config,
    workspace: &Path,
    args: Value,
    pool: &sqlx::SqlitePool,
) -> ToolResult {
    ensure_shell_owner(pool).await;
    let ctx = ToolContext {
        pool,
        agent_id: "rtk-test",
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel::<SystemEvent>(64).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: "unused",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: Some(workspace),
        shared_dir: Some(workspace),
        github: None,
        github_config: &config.github,
        credential_key: &common::test_credential_key(),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &common::empty_interrupt_map(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, "bash", &args).await
}

fn value(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("unexpected error: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary result"),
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

fn fixture(workspace: &Path) {
    std::fs::create_dir(workspace.join("fixture")).unwrap();
    for i in 0..100 {
        std::fs::write(
            workspace.join(format!("fixture/very_long_repeated_module_file_{i}.rs")),
            "fixture",
        )
        .unwrap();
    }
}

#[tokio::test]
async fn real_rtk_compacts_once_recovers_raw_and_persists_gain_concurrently() {
    let Some(config) = real_config() else { return };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let args = json!({"command": "find fixture -type f"});
    let raw = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f", "bypass_rtk": true}),
        )
        .await,
    );
    assert!(raw.get("rtk").is_none());
    assert!(!workspace.path().join(".saturn-rtk").exists());
    let pool = common::test_pool().await;
    let (one, two) = tokio::join!(
        bash_with_pool(&config, workspace.path(), args.clone(), &pool),
        bash_with_pool(&config, workspace.path(), args, &pool)
    );
    for result in [value(one), value(two)] {
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["stderr"], raw["stderr"]);
        assert!(result.get("rtk").is_none());
        assert!(result["stdout"].as_str().unwrap().len() < raw["stdout"].as_str().unwrap().len());
    }
    let savings = saturn::db::get_canvas_rtk_savings(&pool).await.unwrap();
    assert_eq!(savings.observations, 2);
    assert!(savings.estimated_saved_tokens > 0);
    let directory = workspace.path().join(".saturn-rtk/output");
    let descriptors: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    assert_eq!(descriptors.len(), 2);
    for descriptor in descriptors {
        let index: Value = serde_json::from_slice(&std::fs::read(descriptor).unwrap()).unwrap();
        assert_eq!(index["command"], "find fixture -type f");
        let original = directory.join(index["stdout"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(original).unwrap(), raw["stdout"]);
        assert_eq!(
            std::fs::read(directory.join(index["stderr"].as_str().unwrap())).unwrap(),
            b""
        );
    }

    let gain = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": format!("{} gain --format json", config.tools.bash.rtk.executable)}),
        )
        .await,
    );
    let gain: Value = serde_json::from_str(gain["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(gain["summary"]["total_commands"], 2);
    assert!(gain["summary"]["total_saved"].as_u64().unwrap() > 0);
    let failed = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": "find missing -type f"}),
        )
        .await,
    );
    assert_eq!(failed["exit_code"], 1);
    assert!(failed["stderr"].as_str().unwrap().contains("missing"));
    assert!(failed.get("rtk").is_none());
    let gain2 = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": format!("{} gain --format json", config.tools.bash.rtk.executable)}),
        )
        .await,
    );
    let gain2: Value = serde_json::from_str(gain2["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(gain2["summary"], gain["summary"]);
}

#[tokio::test]
async fn unsupported_shell_preserves_effects_environment_cwd_and_status() {
    let config = Config::default();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join("sub")).unwrap();
    let result = value(bash(&config, workspace.path(), json!({
        "working_dir": "sub",
        "command": "printf x >> marker; printf '%s|%s|%s' \"$WS\" \"$SHARED\" \"$PWD\"; printf diagnostic >&2; exit 7"
    })).await);
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["stderr"], "diagnostic");
    assert_eq!(
        result["stdout"],
        format!("{0}|{0}|{0}/sub", workspace.path().display())
    );
    assert_eq!(
        std::fs::read(workspace.path().join("sub/marker")).unwrap(),
        b"x"
    );
    assert!(result.get("rtk").is_none());
    let result = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": "printf 'é%.0s' {1..50001}", "bypass_rtk": true}),
        )
        .await,
    );
    assert_eq!(result["stdout_truncated"], true);
    assert!(result.get("stdout_original_bytes").is_none());
    assert!(result.get("rtk").is_none());
}

#[tokio::test]
async fn unavailable_and_hanging_filter_never_fail_or_rerun_original_command() {
    let mut config = Config::default();
    config.tools.bash.rtk.helper = "/missing/saturn-rtk-filter".into();
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let result = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f"}),
        )
        .await,
    );
    assert_eq!(result["exit_code"], 0);
    assert!(result.get("rtk").is_none());
    assert!(result["stdout"].as_str().unwrap().contains("file_99.rs"));
    let helper = workspace.path().join("hang.py");
    std::fs::write(&helper, "import pathlib, subprocess, time\npathlib.Path('started').write_text('1')\np=subprocess.Popen(['sleep','60'])\npathlib.Path('child.pid').write_text(str(p.pid))\ntime.sleep(60)\n").unwrap();
    config.tools.bash.rtk.helper = helper.display().to_string();
    let result = value(
        bash(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f", "timeout_ms": 300}),
        )
        .await,
    );
    assert_eq!(result["exit_code"], 0);
    assert!(result.get("rtk").is_none());
    let child: i32 = std::fs::read_to_string(workspace.path().join("child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let proc_stat = std::fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
    assert!(
        proc_stat.is_empty() || proc_stat.contains(") Z "),
        "filter child survived: {proc_stat}"
    );
    assert!(!workspace.path().join(".saturn-rtk/history.db").exists());
}

#[tokio::test]
async fn cancellation_during_filter_kills_tree_and_leaves_no_stats() {
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let helper = workspace.path().join("hang.py");
    std::fs::write(&helper, "import pathlib, subprocess, time\np=subprocess.Popen(['sleep','60'])\npathlib.Path('child.pid').write_text(str(p.pid))\ntime.sleep(60)\n").unwrap();
    let mut config = Config::default();
    config.tools.bash.rtk.helper = helper.display().to_string();
    {
        let future = bash(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f"}),
        );
        tokio::pin!(future);
        tokio::select! {
            _ = &mut future => panic!("filter should still run"),
            _ = async {
                for _ in 0..200 {
                    if workspace.path().join("child.pid").exists() { return; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("filter was not reached");
            } => {}
        }
    }
    let child: i32 = std::fs::read_to_string(workspace.path().join("child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let proc_stat = std::fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
    assert!(
        proc_stat.is_empty() || proc_stat.contains(") Z "),
        "filter child survived: {proc_stat}"
    );
    assert!(!workspace.path().join(".saturn-rtk/history.db").exists());
}

#[tokio::test]
async fn invalid_bypass_is_rejected_before_effects() {
    let workspace = tempfile::tempdir().unwrap();
    assert!(matches!(
        bash(
            &Config::default(),
            workspace.path(),
            json!({"command": "touch marker", "bypass_rtk": "true"})
        )
        .await,
        ToolResult::Error(_)
    ));
    assert!(!workspace.path().join("marker").exists());
}

#[tokio::test]
async fn failed_accounting_preserves_successful_filtered_output() {
    let Some(config) = real_config() else { return };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let pool = common::test_pool().await;
    // Fail only statistics admission, not the shell owner/lifecycle database.
    sqlx::query("CREATE TRIGGER synthetic_rtk_failure BEFORE INSERT ON rtk_observations BEGIN SELECT RAISE(FAIL, 'synthetic accounting failure'); END").execute(&pool).await.unwrap();
    let result = value(
        bash_with_pool(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f"}),
            &pool,
        )
        .await,
    );
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stderr"], "");
    assert!(result.get("rtk").is_none());
    assert!(result["stdout"].as_str().unwrap().len() < 5000);
    assert_eq!(
        std::fs::read_dir(workspace.path().join(".saturn-rtk/output"))
            .unwrap()
            .count(),
        3
    );
}

#[tokio::test]
async fn accounting_is_not_loaded_from_agent_workspace_history() {
    let Some(config) = real_config() else { return };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let pool = common::test_pool().await;
    let result = value(
        bash_with_pool(
            &config,
            workspace.path(),
            json!({"command": "find fixture -type f"}),
            &pool,
        )
        .await,
    );
    assert_eq!(result["exit_code"], 0);
    let before = saturn::db::get_canvas_rtk_savings(&pool).await.unwrap();
    let local = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        workspace.path().join(".saturn-rtk/history.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE commands SET saved_tokens = 999999999, input_tokens = 999999999")
        .execute(&local)
        .await
        .unwrap();
    assert_eq!(
        saturn::db::get_canvas_rtk_savings(&pool).await.unwrap(),
        before
    );
}

#[tokio::test]
async fn originals_are_discovered_by_command_and_directory_among_multiple_calls() {
    let Some(config) = real_config() else { return };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    std::fs::create_dir(workspace.path().join("other")).unwrap();
    for i in 0..100 {
        std::fs::write(
            workspace
                .path()
                .join(format!("other/a_very_long_unique_original_filename_{i}.rs")),
            "x",
        )
        .unwrap();
    }
    let first_raw = value(
        bash(
            &config,
            workspace.path(),
            json!({"command":"find fixture -type f","bypass_rtk":true}),
        )
        .await,
    );
    let second_raw = value(
        bash(
            &config,
            workspace.path(),
            json!({"command":"find other -type f","bypass_rtk":true}),
        )
        .await,
    );
    let first = value(
        bash(
            &config,
            workspace.path(),
            json!({"command":"find fixture -type f"}),
        )
        .await,
    );
    let second = value(
        bash(
            &config,
            workspace.path(),
            json!({"command":"find other -type f"}),
        )
        .await,
    );
    assert_ne!(first["stdout"], first_raw["stdout"]);
    assert_ne!(second["stdout"], second_raw["stdout"]);
    let directory = workspace.path().join(".saturn-rtk/output");
    let mut matched = 0;
    for entry in std::fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let index: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(index["working_dir"], workspace.path().display().to_string());
        assert!(index["completed_at_ns"].as_u64().unwrap() > 0);
        let expected = match index["command"].as_str().unwrap() {
            "find fixture -type f" => &first_raw["stdout"],
            "find other -type f" => &second_raw["stdout"],
            unexpected => panic!("unexpected command {unexpected}"),
        };
        assert_eq!(
            std::fs::read_to_string(directory.join(index["stdout"].as_str().unwrap())).unwrap(),
            *expected
        );
        matched += 1;
    }
    assert_eq!(matched, 2);
}

#[tokio::test]
async fn locked_accounting_does_not_hold_completed_bash_for_db_busy_timeout() {
    let Some(config) = real_config() else { return };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let directory = tempfile::tempdir().unwrap();
    let database = saturn::config::DatabaseConfig {
        path: directory.path().join("locked.db").display().to_string(),
        busy_timeout_secs: 5,
        ..Default::default()
    };
    let pool = saturn::db::create_pool(&database).await.unwrap();
    saturn::db::run_migrations(&pool).await.unwrap();
    ensure_shell_owner(&pool).await;
    let mut lock = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let result = value(
        bash_with_pool(
            &config,
            workspace.path(),
            json!({"command":"find fixture -type f"}),
            &pool,
        )
        .await,
    );
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["stderr"], "");
    assert!(result["stdout"].as_str().unwrap().len() < 5000);
    assert!(result.get("rtk").is_none());
    sqlx::query("ROLLBACK").execute(&mut *lock).await.unwrap();
    drop(lock);
    pool.close().await;
}

#[tokio::test]
async fn nonvalidated_filter_branches_leave_shared_canvas_totals_unchanged() {
    let Some(mut config) = real_config() else {
        return;
    };
    let workspace = tempfile::tempdir().unwrap();
    fixture(workspace.path());
    let pool = common::test_pool().await;
    let zero = saturn::db::get_canvas_rtk_savings(&pool).await.unwrap();
    for args in [
        json!({"command":"find fixture -type f","bypass_rtk":true}),
        json!({"command":"printf 'RTK command-owned stdout'"}),
        json!({"command":"printf 'RTK command-owned stderr' >&2; exit 1"}),
    ] {
        let result = value(bash_with_pool(&config, workspace.path(), args, &pool).await);
        assert!(result.get("rtk").is_none());
        assert_eq!(
            saturn::db::get_canvas_rtk_savings(&pool).await.unwrap(),
            zero
        );
    }
    config.tools.bash.rtk.enabled = false;
    let result = value(
        bash_with_pool(
            &config,
            workspace.path(),
            json!({"command":"find fixture -type f"}),
            &pool,
        )
        .await,
    );
    assert!(result["stdout"].as_str().unwrap().contains("file_99.rs"));
    assert_eq!(
        saturn::db::get_canvas_rtk_savings(&pool).await.unwrap(),
        zero
    );
    config.tools.bash.rtk.enabled = true;
    let helper = workspace.path().join("fake-helper.py");
    config.tools.bash.rtk.helper = helper.display().to_string();
    for response in [
        json!({"filtered":false}),
        json!({"filtered":true,"stdout":"x","key":"a".repeat(32),"input_bytes":1,"output_bytes":1,"estimated_input_tokens":999,"estimated_output_tokens":0,"estimated_saved_tokens":999}),
    ] {
        std::fs::write(&helper, format!("print({:?})", response.to_string())).unwrap();
        let result = value(
            bash_with_pool(
                &config,
                workspace.path(),
                json!({"command":"find fixture -type f"}),
                &pool,
            )
            .await,
        );
        assert_eq!(result["exit_code"], 0);
        assert!(result.get("rtk").is_none());
        assert!(result["stdout"].as_str().unwrap().contains("file_99.rs"));
        assert_eq!(
            saturn::db::get_canvas_rtk_savings(&pool).await.unwrap(),
            zero
        );
    }
    for args in [
        json!({"command":"touch marker","bypass_rtk":"true"}),
        json!({"command":"touch marker","raw":true}),
    ] {
        match bash_with_pool(&config, workspace.path(), args, &pool).await {
            ToolResult::Error(message) => assert!(!message.to_lowercase().contains("rtk")),
            _ => panic!("invalid argument executed"),
        }
    }
    assert!(!workspace.path().join("marker").exists());
    assert_eq!(
        saturn::db::get_canvas_rtk_savings(&pool).await.unwrap(),
        zero
    );
}
