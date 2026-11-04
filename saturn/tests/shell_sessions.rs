//! Deterministic real child/DB/tool/lifecycle tests; no provider calls.
mod common;
use saturn::{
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
    c.tools.bash.yield_ms = 30;
    c.tools.bash.rtk.enabled = false;
    c.workspace.enabled = false;
    c
}
async fn setup() -> (SqlitePool, Config, String) {
    let pool = common::test_pool().await;
    let id = common::create_test_agent(&pool, "shell-owner", None)
        .await
        .id;
    (pool, config(), id)
}
async fn completion(pool: &SqlitePool, owner: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(4),async {
        loop {
            let row:Option<(String,String,String)>=sqlx::query_as("SELECT payload, urgency, msg_type FROM messages WHERE to_agent=? AND payload LIKE 'Shell completion:%' ORDER BY created_at LIMIT 1").bind(owner).fetch_optional(pool).await.unwrap();
            if let Some((payload,urgency,kind))=row {return json!({"payload":payload,"urgency":urgency,"kind":kind});}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("completion push")
}
#[tokio::test]
async fn yield_partial_push_owner_controls_and_fresh_shell_positive_control() {
    let (pool, c, owner) = setup().await;
    let job = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"printf begin; sleep .2; printf end; printf err >&2"}),
    )
    .await);
    let handle = job["handle"].as_str().expect("yield handle");
    assert_eq!(job["running"], true);
    assert_eq!(job["stdout"], "begin");
    let other = common::create_test_agent(&pool, "not-owner", None).await.id;
    for tool in ["shell_read", "shell_write", "shell_kill"] {
        assert!(matches!(
            call(
                &pool,
                &c,
                &other,
                tool,
                json!({"handle":handle,"input":"x"})
            )
            .await,
            ToolResult::Error(_)
        ));
    }
    let receipt = completion(&pool, &owner).await;
    assert_eq!(receipt["urgency"], "normal");
    assert_eq!(receipt["kind"], "system");
    assert!(receipt["payload"].as_str().unwrap().contains("beginend"));
    let read = ok(call(
        &pool,
        &c,
        &owner,
        "shell_read",
        json!({"handle":handle,"offset":5}),
    )
    .await);
    assert!(read["output"].as_str().unwrap().contains("end"));
    let listed = ok(call(&pool, &c, &owner, "shell_list", json!({})).await);
    assert_eq!(listed["handles"][0]["handle"], handle);
    let fast = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"export SHELL_PHASE_SENTINEL=yes; cd /; printf fast"}),
    )
    .await);
    assert_eq!(fast["stdout"], "fast");
    let fresh = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"printf %s ${SHELL_PHASE_SENTINEL-unset}"}),
    )
    .await);
    assert_eq!(fresh["stdout"], "unset");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE to_agent=? AND payload LIKE 'Shell completion:%'",
    )
    .bind(&owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
}
#[tokio::test]
async fn stdin_write_eof_and_explicit_hard_deadline() {
    let (pool, c, owner) = setup().await;
    let job = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"cat; printf done"}),
    )
    .await);
    let h = job["handle"].as_str().unwrap();
    ok(call(
        &pool,
        &c,
        &owner,
        "shell_write",
        json!({"handle":h,"input":"interactive\n","eof":true}),
    )
    .await);
    completion(&pool, &owner).await;
    let read = ok(call(&pool, &c, &owner, "shell_read", json!({"handle":h})).await);
    assert!(read["output"]
        .as_str()
        .unwrap()
        .contains("interactive\ndone"));
    assert!(matches!(
        call(
            &pool,
            &c,
            &owner,
            "bash",
            json!({"command":"sleep 2","timeout_ms":10})
        )
        .await,
        ToolResult::Error(_)
    ));
}
#[tokio::test]
async fn dropping_foreground_tool_future_keeps_process_and_pushes_once() {
    let (pool, mut c, owner) = setup().await;
    c.tools.bash.yield_ms = 1000;
    let future = call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"sleep .15; printf survived-interrupt"}),
    );
    assert!(tokio::time::timeout(Duration::from_millis(40), future)
        .await
        .is_err());
    let receipt = completion(&pool, &owner).await;
    assert!(receipt["payload"]
        .as_str()
        .unwrap()
        .contains("survived-interrupt"));
    let listed = ok(call(&pool, &c, &owner, "shell_list", json!({})).await);
    assert_eq!(listed["handles"].as_array().unwrap().len(), 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE to_agent=?")
        .bind(&owner)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}
#[tokio::test]
async fn cap_protects_recent_kill_and_prune_exited_first() {
    let (pool, mut c, owner) = setup().await;
    c.tools.bash.max_sessions = 1;
    let first = ok(call(&pool, &c, &owner, "bash", json!({"command":"sleep 20"})).await);
    let h = first["handle"].as_str().unwrap();
    assert!(matches!(
        call(
            &pool,
            &c,
            &owner,
            "bash",
            json!({"command":"touch should-not-execute"})
        )
        .await,
        ToolResult::Error(_)
    ));
    ok(call(&pool, &c, &owner, "shell_kill", json!({"handle":h})).await);
    let second = ok(call(&pool, &c, &owner, "bash", json!({"command":"sleep .1"})).await);
    assert_ne!(second["handle"], first["handle"]);
    assert!(matches!(
        call(&pool, &c, &owner, "shell_read", json!({"handle":h})).await,
        ToolResult::Error(_)
    ));
    ok(call(
        &pool,
        &c,
        &owner,
        "shell_kill",
        json!({"handle":second["handle"]}),
    )
    .await);
}
#[tokio::test]
async fn termination_fence_cleans_before_workspace_deletion_and_prevents_new_spawn() {
    let (pool, mut c, owner) = setup().await;
    let root = tempfile::tempdir().unwrap();
    c.workspace.enabled = true;
    c.workspace.root = root.path().to_string_lossy().into_owned();
    let dir = root.path().join("agents").join(&owner);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("late");
    let job = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":format!("sleep .5; touch '{}'",marker.display())}),
    )
    .await);
    saturn::lifecycle::terminate(
        &pool,
        &broadcast::channel(32).0,
        &c.workspace,
        &Default::default(),
        &owner,
        "test",
    )
    .await
    .unwrap();
    assert!(!dir.exists());
    let handles = ok(call(&pool, &c, &owner, "shell_list", json!({})).await);
    assert_eq!(handles["handles"], json!([]));
    assert!(matches!(
        call(&pool, &c, &owner, "bash", json!({"command":"true"})).await,
        ToolResult::Error(_)
    ));
    assert!(matches!(
        call(
            &pool,
            &c,
            &owner,
            "shell_read",
            json!({"handle":job["handle"]})
        )
        .await,
        ToolResult::Error(_)
    ));
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE to_agent=? AND payload LIKE 'Shell completion:%'",
    )
    .bind(&owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn managed_group_cleanup_preserves_leader_exit_and_legacy_quick_orphans() {
    let (pool, mut c, owner) = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed");
    let command = format!(
        "(sleep .4; touch '{}') >/dev/null 2>&1 & sleep .15; exit 7",
        managed.display()
    );
    let job = ok(call(&pool, &c, &owner, "bash", json!({"command":command})).await);
    assert_eq!(job["running"], true);
    completion(&pool, &owner).await;
    let read = ok(call(
        &pool,
        &c,
        &owner,
        "shell_read",
        json!({"handle":job["handle"]}),
    )
    .await);
    assert_eq!(read["state"]["exit_code"], 7);
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(!managed.exists(), "managed descendant was not stopped");
    let legacy = dir.path().join("legacy");
    c.tools.bash.yield_ms = 1000;
    let command = format!(
        "(sleep .1; touch '{}') >/dev/null 2>&1 & printf quick",
        legacy.display()
    );
    let fast = ok(call(&pool, &c, &owner, "bash", json!({"command":command})).await);
    assert_eq!(fast["stdout"], "quick");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !legacy.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn capped_preview_full_artifact_offsets_and_pool_runtime_isolation() {
    let (pool, c, owner) = setup().await;
    let job = ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":"sleep .1; head -c 70000 /dev/zero | tr '\\0' x"}),
    )
    .await);
    completion(&pool, &owner).await;
    let list = ok(call(&pool, &c, &owner, "shell_list", json!({})).await);

    assert_eq!(list["handles"][0]["output_bytes"], 70000);
    let tail = ok(call(
        &pool,
        &c,
        &owner,
        "shell_read",
        json!({"handle":job["handle"],"offset":50000}),
    )
    .await);
    assert_eq!(tail["output"].as_str().unwrap().len(), 20000);
    assert_eq!(tail["next_offset"], 70000);
    assert!(matches!(
        call(
            &pool,
            &c,
            &owner,
            "read_file",
            json!({"path":tail["state"]["artifact"]})
        )
        .await,
        ToolResult::Error(_)
    ));
    // Same pool/owner but a different runtime config must not gain access.
    let other_runtime = config();
    assert!(matches!(
        call(
            &pool,
            &other_runtime,
            &owner,
            "shell_read",
            json!({"handle":job["handle"]})
        )
        .await,
        ToolResult::Error(_)
    ));
}

#[tokio::test]
async fn completed_foreground_original_streams_include_the_final_short_tail() {
    let (pool, mut c, owner) = setup().await;
    c.tools.bash.yield_ms = 2000;
    for _ in 0..5 {
        let result=ok(call(&pool,&c,&owner,"bash",json!({"command":"head -c 16387 /dev/zero | tr '\\0' x; printf STDOUT_TAIL; head -c 8003 /dev/zero | tr '\\0' y >&2; printf STDERR_TAIL >&2"})).await);
        assert_eq!(result["running"], false);
        assert_eq!(
            result["stdout"],
            format!("{}STDOUT_TAIL", "x".repeat(16387))
        );
        assert_eq!(result["stderr"], format!("{}STDERR_TAIL", "y".repeat(8003)));
    }
}

#[tokio::test]
async fn cancelled_admission_has_no_command_side_effect_before_runtime_handoff() {
    let (pool, c, owner) = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("command-ran");
    let fence = saturn::workspace::lock_agent_workspace(&owner).await;
    let future = call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":format!("touch '{}'",marker.display())}),
    );
    assert!(tokio::time::timeout(Duration::from_millis(30), future)
        .await
        .is_err());
    drop(fence);
    assert!(!marker.exists());
    // Positive control: the same admitted command really can create the marker.
    ok(call(
        &pool,
        &c,
        &owner,
        "bash",
        json!({"command":format!("touch '{}'",marker.display())}),
    )
    .await);
    assert!(marker.exists());
}
