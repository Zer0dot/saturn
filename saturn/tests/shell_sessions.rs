//! Deterministic real child/DB/tool/lifecycle tests; no provider calls.
mod common;
use common::{scalar, wait_for, wait_until, ToolResultExt, ToolRig};
use saturn::config::Config;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::time::Duration;

fn bash(command: &str) -> Value {
    json!({ "command": command })
}

const COMPLETIONS: &str =
    "SELECT count(*) FROM messages WHERE to_agent=? AND payload LIKE 'Shell completion:%'";

/// A fresh shell runtime: each config owns its own `ShellRuntime`.
fn runtime(pool: &SqlitePool) -> ToolRig {
    let mut c = Config::default();
    c.tools.bash.yield_ms = 30;
    c.tools.bash.rtk.enabled = false;
    c.workspace.enabled = false;
    ToolRig::with_config(pool, c)
}

async fn setup() -> (ToolRig, String) {
    let pool = common::test_pool().await;
    let id = common::create_test_agent(&pool, "shell-owner", None)
        .await
        .id;
    (runtime(&pool), id)
}

/// First completion push as `(payload, urgency, msg_type)`.
async fn completion(pool: &SqlitePool, owner: &str) -> (String, String, String) {
    wait_for("completion push", Duration::from_secs(4), || async {
        sqlx::query_as("SELECT payload, urgency, msg_type FROM messages WHERE to_agent=? AND payload LIKE 'Shell completion:%' ORDER BY created_at LIMIT 1")
            .bind(owner)
            .fetch_optional(pool)
            .await
            .unwrap()
    })
    .await
}

#[tokio::test]
async fn yield_partial_push_owner_controls_and_fresh_shell_positive_control() {
    let (rig, owner) = setup().await;
    let command = "printf begin; sleep .2; printf end; printf err >&2";
    let job = rig.run(&owner, "bash", bash(command)).await.ok();
    let handle = job["handle"].as_str().expect("yield handle");
    assert_eq!(job["running"], true);
    assert_eq!(job["stdout"], "begin");
    let other = common::create_test_agent(&rig.pool, "not-owner", None)
        .await
        .id;
    for tool in ["shell_read", "shell_write", "shell_kill"] {
        let args = json!({"handle":handle,"input":"x"});
        rig.run(&other, tool, args).await.err();
    }
    let (payload, urgency, kind) = completion(&rig.pool, &owner).await;
    assert_eq!(urgency, "normal");
    assert_eq!(kind, "system");
    assert!(payload.contains("beginend"));
    let args = json!({"handle":handle,"offset":5});
    let read = rig.run(&owner, "shell_read", args).await.ok();
    assert!(read["output"].as_str().unwrap().contains("end"));
    let listed = rig.run(&owner, "shell_list", json!({})).await.ok();
    assert_eq!(listed["handles"][0]["handle"], handle);
    let command = "export SHELL_PHASE_SENTINEL=yes; cd /; printf fast";
    let fast = rig.run(&owner, "bash", bash(command)).await.ok();
    assert_eq!(fast["stdout"], "fast");
    let command = "printf %s ${SHELL_PHASE_SENTINEL-unset}";
    let fresh = rig.run(&owner, "bash", bash(command)).await.ok();
    assert_eq!(fresh["stdout"], "unset");
    assert_eq!(scalar::<i64>(&rig.pool, COMPLETIONS, &[&owner]).await, 1);
}

#[tokio::test]
async fn stdin_write_eof_and_explicit_hard_deadline() {
    let (rig, owner) = setup().await;
    let job = rig.run(&owner, "bash", bash("cat; printf done")).await.ok();
    let h = job["handle"].as_str().unwrap();
    let args = json!({"handle":h,"input":"interactive\n","eof":true});
    rig.run(&owner, "shell_write", args).await.ok();
    completion(&rig.pool, &owner).await;
    let read = rig
        .run(&owner, "shell_read", json!({"handle":h}))
        .await
        .ok();
    assert!(read["output"]
        .as_str()
        .unwrap()
        .contains("interactive\ndone"));
    let args = json!({"command":"sleep 2","timeout_ms":10});
    rig.run(&owner, "bash", args).await.err();
}

#[tokio::test]
async fn dropping_foreground_tool_future_keeps_process_and_pushes_once() {
    let (mut rig, owner) = setup().await;
    rig.config.tools.bash.yield_ms = 1000;
    let command = "sleep .15; printf survived-interrupt";
    let future = rig.run(&owner, "bash", bash(command));
    assert!(tokio::time::timeout(Duration::from_millis(40), future)
        .await
        .is_err());
    let (payload, _, _) = completion(&rig.pool, &owner).await;
    assert!(payload.contains("survived-interrupt"));
    let listed = rig.run(&owner, "shell_list", json!({})).await.ok();
    assert_eq!(listed["handles"].as_array().unwrap().len(), 1);
    let sql = "SELECT count(*) FROM messages WHERE to_agent=?";
    assert_eq!(scalar::<i64>(&rig.pool, sql, &[&owner]).await, 1);
}

#[tokio::test]
async fn cap_protects_recent_kill_and_prune_exited_first() {
    let (mut rig, owner) = setup().await;
    rig.config.tools.bash.max_sessions = 1;
    let first = rig.run(&owner, "bash", bash("sleep 20")).await.ok();
    let h = first["handle"].as_str().unwrap();
    rig.run(&owner, "bash", bash("touch should-not-execute"))
        .await
        .err();
    rig.run(&owner, "shell_kill", json!({"handle":h}))
        .await
        .ok();
    let second = rig.run(&owner, "bash", bash("sleep .1")).await.ok();
    assert_ne!(second["handle"], first["handle"]);
    rig.run(&owner, "shell_read", json!({"handle":h}))
        .await
        .err();
    let args = json!({"handle":second["handle"]});
    rig.run(&owner, "shell_kill", args).await.ok();
}

#[tokio::test]
async fn termination_fence_cleans_before_workspace_deletion_and_prevents_new_spawn() {
    let (mut rig, owner) = setup().await;
    let root = tempfile::tempdir().unwrap();
    rig.config.workspace.enabled = true;
    rig.config.workspace.root = root.path().to_string_lossy().into_owned();
    let dir = root.path().join("agents").join(&owner);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("late");
    let command = format!("sleep .5; touch '{}'", marker.display());
    let job = rig.run(&owner, "bash", bash(&command)).await.ok();
    saturn::lifecycle::terminate(
        &rig.pool,
        &rig.events,
        &rig.config.workspace,
        &Default::default(),
        &owner,
        "test",
    )
    .await
    .unwrap();
    assert!(!dir.exists());
    let handles = rig.run(&owner, "shell_list", json!({})).await.ok();
    assert_eq!(handles["handles"], json!([]));
    rig.run(&owner, "bash", bash("true")).await.err();
    let args = json!({"handle":job["handle"]});
    rig.run(&owner, "shell_read", args).await.err();
    assert_eq!(scalar::<i64>(&rig.pool, COMPLETIONS, &[&owner]).await, 0);
}

#[tokio::test]
async fn managed_group_cleanup_preserves_leader_exit_and_legacy_quick_orphans() {
    let (mut rig, owner) = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed");
    let command = format!(
        "(sleep .4; touch '{}') >/dev/null 2>&1 & sleep .15; exit 7",
        managed.display()
    );
    let job = rig.run(&owner, "bash", bash(&command)).await.ok();
    assert_eq!(job["running"], true);
    completion(&rig.pool, &owner).await;
    let args = json!({"handle":job["handle"]});
    let read = rig.run(&owner, "shell_read", args).await.ok();
    assert_eq!(read["state"]["exit_code"], 7);
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(!managed.exists(), "managed descendant was not stopped");
    let legacy = dir.path().join("legacy");
    rig.config.tools.bash.yield_ms = 1000;
    let command = format!(
        "(sleep .1; touch '{}') >/dev/null 2>&1 & printf quick",
        legacy.display()
    );
    let fast = rig.run(&owner, "bash", bash(&command)).await.ok();
    assert_eq!(fast["stdout"], "quick");
    wait_until("quick-path orphan ran", Duration::from_secs(2), || async {
        legacy.exists()
    })
    .await;
}

#[tokio::test]
async fn capped_preview_full_artifact_offsets_and_pool_runtime_isolation() {
    let (rig, owner) = setup().await;
    let command = "sleep .1; head -c 70000 /dev/zero | tr '\\0' x";
    let job = rig.run(&owner, "bash", bash(command)).await.ok();
    completion(&rig.pool, &owner).await;
    let list = rig.run(&owner, "shell_list", json!({})).await.ok();
    assert_eq!(list["handles"][0]["output_bytes"], 70000);
    let args = json!({"handle":job["handle"],"offset":50000});
    let tail = rig.run(&owner, "shell_read", args).await.ok();
    assert_eq!(tail["output"].as_str().unwrap().len(), 20000);
    assert_eq!(tail["next_offset"], 70000);
    let args = json!({"path":tail["state"]["artifact"]});
    rig.run(&owner, "read_file", args).await.err();
    // Same pool/owner but a different runtime config must not gain access.
    let other_runtime = runtime(&rig.pool);
    let args = json!({"handle":job["handle"]});
    other_runtime.run(&owner, "shell_read", args).await.err();
}

#[tokio::test]
async fn completed_foreground_original_streams_include_the_final_short_tail() {
    let (mut rig, owner) = setup().await;
    rig.config.tools.bash.yield_ms = 2000;
    let command = "head -c 16387 /dev/zero | tr '\\0' x; printf STDOUT_TAIL; head -c 8003 /dev/zero | tr '\\0' y >&2; printf STDERR_TAIL >&2";
    for _ in 0..5 {
        let result = rig.run(&owner, "bash", bash(command)).await.ok();
        assert_eq!(result["running"], false);
        let stdout = format!("{}STDOUT_TAIL", "x".repeat(16387));
        assert_eq!(result["stdout"], stdout);
        assert_eq!(result["stderr"], format!("{}STDERR_TAIL", "y".repeat(8003)));
    }
}

#[tokio::test]
async fn cancelled_admission_has_no_command_side_effect_before_runtime_handoff() {
    let (rig, owner) = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("command-ran");
    let touch = bash(&format!("touch '{}'", marker.display()));
    let fence = saturn::workspace::lock_agent_workspace(&owner).await;
    let future = rig.run(&owner, "bash", touch.clone());
    assert!(tokio::time::timeout(Duration::from_millis(30), future)
        .await
        .is_err());
    drop(fence);
    assert!(!marker.exists());
    // Positive control: the same admitted command creates the marker, though
    // it may yield first.
    rig.run(&owner, "bash", touch).await.ok();
    let ran = || async { marker.exists() };
    wait_until("the command runs", common::WAIT_DEADLINE, ran).await;
}
