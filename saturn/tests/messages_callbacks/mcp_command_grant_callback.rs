//! A binary off the MCP command allowlist is offered to the user; only the
//! user's own Approve adds it, launchers and agent-writable binaries are
//! never offered or added, every spawn rechecks the list, and the approved
//! list is listed and removable over the settings API.

use crate::common::{create_test_agent, exec_tool, scalar, test_pool, Api, ToolResultExt};
use crate::support::{answer, grant_ask, post_answer};
use axum::http::StatusCode;
use saturn::config::McpConfig;
use saturn::db;
use saturn::mcp::command_allowlist;
use saturn::mcp::{McpServerSpec, McpSpawnConfig, McpSupervisor};
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

/// A non-launcher binary in a system dir that exits at once without args:
/// its bare name and the canonical file it resolves to.
fn system_bin() -> Option<(String, PathBuf)> {
    let found = ["cmp", "diff", "tar", "ls", "false"]
        .iter()
        .find_map(|name| {
            let dir = command_allowlist::system_dirs()
                .into_iter()
                .find(|dir| std::fs::symlink_metadata(dir.join(name)).is_ok())?;
            let canonical = std::fs::canonicalize(dir.join(name)).ok()?;
            let ok = command_allowlist::trusted(&dir.join(name))
                && command_allowlist::never_allowed(name, &canonical, &[]).is_none();
            ok.then(|| (name.to_string(), canonical))
        });
    if found.is_none() {
        eprintln!("skipping: no root-owned test binary in the system dirs");
    }
    found
}

/// A file agents could have written: owned by the test user, not root.
fn agent_bin(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, "#!/nonexistent/interpreter\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let canonical = std::fs::canonicalize(&path).unwrap();
    (dir, canonical)
}

async fn approved(pool: &SqlitePool) -> Vec<String> {
    let entries = command_allowlist::load(pool).await.unwrap();
    entries.into_iter().map(|e| e.path).collect()
}

async fn callbacks(pool: &SqlitePool) -> i64 {
    let sql = "SELECT COUNT(*) FROM callbacks WHERE purpose = ?";
    scalar(pool, sql, &[command_allowlist::PURPOSE]).await
}

/// An approval prompt for `path` that the tool never raised.
async fn forged_prompt(pool: &SqlitePool, agent_id: &str, path: &str) -> String {
    let purpose = command_allowlist::PURPOSE;
    grant_ask(pool, agent_id, None, "Allow?", purpose, path)
        .await
        .id
}

#[cfg(not(feature = "hosted"))]
#[tokio::test]
async fn only_the_users_approval_adds_an_unlisted_binary() {
    let Some((name, bin)) = system_bin() else {
        return;
    };
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let other = create_test_agent(&pool, "forger", None).await;
    let args = json!({"name": "x", "command": name, "args": ["--stdio"]});

    let asked = exec_tool(&pool, &agent.id, "create_mcp_integration", args.clone())
        .await
        .ok();
    assert_eq!(asked["status"], "awaiting_command_approval");
    let callback_id = asked["callback_id"].as_str().unwrap().to_string();
    let sql = "SELECT question FROM callbacks WHERE id = ?";
    let question: String = scalar(&pool, sql, &[&callback_id]).await;
    assert!(
        question.contains(bin.to_str().unwrap()) && question.contains("--stdio"),
        "{question}"
    );
    let again = exec_tool(&pool, &agent.id, "create_mcp_integration", args.clone())
        .await
        .ok();
    assert_eq!(again["callback_id"], asked["callback_id"]);
    assert_eq!(callbacks(&pool).await, 1);

    for forger in [&agent.id, &other.id] {
        let forged = json!({"callback_id": callback_id, "payload": "Approve"});
        let _ = exec_tool(&pool, forger, "send_message", forged).await;
    }
    assert!(approved(&pool).await.is_empty(), "an agent answer approved");

    answer(&api, &agent.id, &callback_id, "Approve").await;
    assert_eq!(approved(&pool).await, [bin.to_str().unwrap()]);

    use saturn::tools::ToolResult::{Error, Success, SuccessWithBinary};
    let text = match exec_tool(&pool, &agent.id, "create_mcp_integration", args).await {
        Success(value) | SuccessWithBinary(value, _) => value.to_string(),
        Error(message) => message,
    };
    assert!(
        !text.contains("allowlist") && !text.contains("awaiting_command_approval"),
        "{text}"
    );
    let rows = db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].config["resolved_command"], bin.to_str().unwrap());
}

#[cfg(not(feature = "hosted"))]
#[tokio::test]
async fn deny_adds_nothing() {
    let Some((name, _)) = system_bin() else {
        return;
    };
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let args = json!({"name": "y", "command": name});
    let asked = exec_tool(&pool, &agent.id, "create_mcp_integration", args)
        .await
        .ok();

    answer(
        &api,
        &agent.id,
        asked["callback_id"].as_str().unwrap(),
        "Deny",
    )
    .await;

    assert!(approved(&pool).await.is_empty());
}

#[tokio::test]
async fn an_already_resolved_callback_grants_nothing() {
    let Some((_, bin)) = system_bin() else {
        return;
    };
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let id = forged_prompt(&pool, &agent.id, bin.to_str().unwrap()).await;
    db::fail_callback(&pool, &id, "expired").await.unwrap();

    let reply = post_answer(&api, &agent.id, &id, "Approve").await;

    assert!(!reply.status.is_success(), "{}", reply.status);
    assert!(approved(&pool).await.is_empty());
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn hosted_refuses_without_asking() {
    let Some((name, _)) = system_bin() else {
        return;
    };
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let args = json!({"name": "z", "command": name});

    let error = exec_tool(&pool, &agent.id, "create_mcp_integration", args)
        .await
        .err();

    assert!(error.contains("create_remote_mcp_integration"), "{error}");
    assert_eq!(callbacks(&pool).await, 0);
}

#[tokio::test]
async fn launchers_and_agent_writable_binaries_are_never_offered_or_added() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let (_dir, sh) = agent_bin("bash");
    let (_dir2, planted) = agent_bin("mcp-helper");
    let cases = [
        (
            json!({"name": "sh", "command": sh.to_str().unwrap(), "args": ["-c", "npx x"]}),
            &["never allowed", "{credential:NAME}"][..],
        ),
        (
            json!({"name": "planted", "command": planted.to_str().unwrap()}),
            &["install it system-wide"][..],
        ),
    ];
    for (args, needles) in cases {
        let error = exec_tool(&pool, &agent.id, "create_mcp_integration", args)
            .await
            .err();
        for needle in needles {
            assert!(error.contains(needle), "{needle}: {error}");
        }
    }
    assert_eq!(callbacks(&pool).await, 0);

    for path in [&sh, &planted] {
        let forged = forged_prompt(&pool, &agent.id, path.to_str().unwrap()).await;
        answer(&api, &agent.id, &forged, "Approve").await;
    }
    assert!(approved(&pool).await.is_empty());
}

async fn spawn(supervisor: &McpSupervisor, row: &db::Integration, command: &str) -> String {
    let spec = McpServerSpec {
        integration_id: row.id.clone(),
        command: command.to_string(),
        args: Vec::new(),
        env: HashMap::new(),
    };
    match supervisor.register(spec).await {
        Ok(_) => String::new(),
        Err(e) => e.to_string(),
    }
}

#[tokio::test]
async fn every_spawn_rechecks_the_allowlist_and_refuses_planted_links() {
    let Some((name, bin)) = system_bin() else {
        return;
    };
    let bin_path = bin.to_str().unwrap();
    let pool = test_pool().await;
    let policy = McpConfig {
        command_allowlist: Vec::new(),
        ..Default::default()
    };
    let spawn_config = McpSpawnConfig {
        command_policy: Some(policy),
        ..Default::default()
    };
    let supervisor = McpSupervisor::new(pool.clone(), spawn_config);
    let owner = create_test_agent(&pool, "owner", None).await;
    let config = json!({"kind": "mcp", "server_target": name, "server_kind": "stdio",
        "status": "connecting", "command": name, "args": []})
    .to_string();
    let attached = db::NewAttachedIntegration::by_agent("mcp", "spawned", &config, &owner.id);
    let row = db::create_attached_integration(&pool, &attached)
        .await
        .unwrap();

    command_allowlist::add(&pool, bin_path).await.unwrap();
    let started = spawn(&supervisor, &row, &name).await;
    assert!(
        !started.contains(command_allowlist::REFUSED_MARKER),
        "{started}"
    );

    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let link = dir.path().join(&name);
    std::os::unix::fs::symlink(&bin, &link).unwrap();
    let planted = spawn(&supervisor, &row, link.to_str().unwrap()).await;
    assert!(
        planted.contains(command_allowlist::REFUSED_MARKER),
        "{planted}"
    );

    command_allowlist::remove(&pool, bin_path).await.unwrap();
    let removed = spawn(&supervisor, &row, &name).await;
    assert!(
        removed.contains(command_allowlist::REFUSED_MARKER) && removed.contains(bin_path),
        "{removed}"
    );
    let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
    assert_eq!(stored.config["status"], "error");
    let last_error = stored.config["last_error"].as_str().unwrap_or("");
    assert!(last_error.starts_with(command_allowlist::REFUSED_MARKER));
}

#[tokio::test]
async fn settings_list_and_remove_round_trip() {
    let (api, pool) = Api::authed().await;
    command_allowlist::add(&pool, "/opt/tools/bin/mcp-a")
        .await
        .unwrap();
    let list = "/api/v1/settings/mcp-commands";
    let remove = "/api/v1/settings/mcp-commands?path=%2Fopt%2Ftools%2Fbin%2Fmcp-a";

    let listed = api.get(list).await.ok();
    assert_eq!(listed[0]["path"], "/opt/tools/bin/mcp-a");
    assert!(listed[0]["added_at"].as_i64().unwrap() > 0);

    api.delete(remove).await.is(StatusCode::NO_CONTENT);
    assert_eq!(api.get(list).await.ok(), json!([]));
    api.delete(remove).await.is(StatusCode::NOT_FOUND);
}
