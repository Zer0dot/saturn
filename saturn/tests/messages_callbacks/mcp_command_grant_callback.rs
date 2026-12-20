//! A binary off the MCP command allowlist is offered to the user; only the
//! user's own Approve adds it, launchers and agent-writable binaries are
//! never offered or added, every spawn rechecks the list, and the approved
//! list is listed and removable over the settings API.

use crate::common::{create_test_agent, test_app_authed};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::config::{Config, McpConfig};
use saturn::db;
use saturn::mcp::command_allowlist;
use saturn::mcp::{McpServerSpec, McpSpawnConfig, McpSupervisor};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use tokio::sync::broadcast;
use tower::ServiceExt;

async fn call(pool: &sqlx::SqlitePool, agent_id: &str, tool: &str, args: Value) -> ToolResult {
    let config = Config::default();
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
        credential_key: &crate::common::test_credential_key(),
        mcp: &McpSupervisor::new(pool.clone(), Default::default()),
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

fn text(result: &ToolResult) -> String {
    match result {
        ToolResult::Success(value) => value.to_string(),
        ToolResult::Error(message) => message.clone(),
        _ => "binary result".into(),
    }
}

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

async fn post_answer(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    callback_id: &str,
    payload: &str,
) -> StatusCode {
    let body = json!({ "payload": payload, "callback_id": callback_id });
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{agent_id}/inbox"))
                .header("content-type", "application/json")
                .header("Cookie", cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

async fn answer(
    app: &axum::Router,
    cookie: &str,
    agent_id: &str,
    callback_id: &str,
    payload: &str,
) {
    let status = post_answer(app, cookie, agent_id, callback_id, payload).await;
    assert!(status.is_success(), "{status}");
}

async fn approved(pool: &sqlx::SqlitePool) -> Vec<String> {
    command_allowlist::load(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.path)
        .collect()
}

async fn callbacks(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM callbacks WHERE purpose = ?")
        .bind(command_allowlist::PURPOSE)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn approval_callback(pool: &sqlx::SqlitePool, agent_id: &str, path: &str) -> String {
    let options = ["Approve".to_string(), "Deny".to_string()];
    db::create_callback(
        pool,
        db::NewCallback {
            question: Some("Allow?"),
            options: Some(&options),
            purpose: Some(command_allowlist::PURPOSE),
            purpose_ref: Some(path),
            ..db::NewCallback::new(&db::MessageSender::Agent(agent_id.to_string()), None, 300)
        },
    )
    .await
    .unwrap()
    .id
}

#[cfg(not(feature = "hosted"))]
#[tokio::test]
async fn only_the_users_approval_adds_an_unlisted_binary() {
    let Some((name, bin)) = system_bin() else {
        return;
    };
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let other = create_test_agent(&pool, "forger", None).await;
    let args = json!({"name": "x", "command": name, "args": ["--stdio"]});

    let ToolResult::Success(asked) =
        call(&pool, &agent.id, "create_mcp_integration", args.clone()).await
    else {
        panic!("expected an approval prompt");
    };
    assert_eq!(asked["status"], "awaiting_command_approval");
    let callback_id = asked["callback_id"].as_str().unwrap().to_string();
    let question: String = sqlx::query_scalar("SELECT question FROM callbacks WHERE id = ?")
        .bind(&callback_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        question.contains(bin.to_str().unwrap()) && question.contains("--stdio"),
        "{question}"
    );
    let ToolResult::Success(again) =
        call(&pool, &agent.id, "create_mcp_integration", args.clone()).await
    else {
        panic!("expected the pending prompt");
    };
    assert_eq!(again["callback_id"], asked["callback_id"]);
    assert_eq!(callbacks(&pool).await, 1);

    for forger in [&agent.id, &other.id] {
        let _ = call(
            &pool,
            forger,
            "send_message",
            json!({"callback_id": callback_id, "payload": "Approve"}),
        )
        .await;
    }
    assert!(approved(&pool).await.is_empty(), "an agent answer approved");

    answer(&app, &cookie, &agent.id, &callback_id, "Approve").await;
    assert_eq!(approved(&pool).await, [bin.to_str().unwrap()]);

    let retried = call(&pool, &agent.id, "create_mcp_integration", args).await;
    let text = text(&retried);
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
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let ToolResult::Success(asked) = call(
        &pool,
        &agent.id,
        "create_mcp_integration",
        json!({"name": "y", "command": name}),
    )
    .await
    else {
        panic!("expected an approval prompt");
    };
    let id = asked["callback_id"].as_str().unwrap();
    answer(&app, &cookie, &agent.id, id, "Deny").await;
    assert!(approved(&pool).await.is_empty());
}

#[tokio::test]
async fn an_already_resolved_callback_grants_nothing() {
    let Some((_, bin)) = system_bin() else {
        return;
    };
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let id = approval_callback(&pool, &agent.id, bin.to_str().unwrap()).await;
    db::fail_callback(&pool, &id, "expired").await.unwrap();
    let status = post_answer(&app, &cookie, &agent.id, &id, "Approve").await;
    assert!(!status.is_success(), "{status}");
    assert!(approved(&pool).await.is_empty());
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn hosted_refuses_without_asking() {
    let Some((name, _)) = system_bin() else {
        return;
    };
    let pool = crate::common::test_pool().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let result = call(
        &pool,
        &agent.id,
        "create_mcp_integration",
        json!({"name": "z", "command": name}),
    )
    .await;
    assert!(
        matches!(&result, ToolResult::Error(m) if m.contains("create_remote_mcp_integration")),
        "{}",
        text(&result)
    );
    assert_eq!(callbacks(&pool).await, 0);
}

#[tokio::test]
async fn launchers_and_agent_writable_binaries_are_never_offered_or_added() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let (_dir, sh) = agent_bin("bash");
    let result = call(
        &pool,
        &agent.id,
        "create_mcp_integration",
        json!({"name": "sh", "command": sh.to_str().unwrap(), "args": ["-c", "npx x"]}),
    )
    .await;
    assert!(
        matches!(&result, ToolResult::Error(m) if m.contains("never allowed") && m.contains("{credential:NAME}")),
        "{}",
        text(&result)
    );
    let (_dir2, planted) = agent_bin("mcp-helper");
    let result = call(
        &pool,
        &agent.id,
        "create_mcp_integration",
        json!({"name": "planted", "command": planted.to_str().unwrap()}),
    )
    .await;
    assert!(
        matches!(&result, ToolResult::Error(m) if m.contains("install it system-wide")),
        "{}",
        text(&result)
    );
    assert_eq!(callbacks(&pool).await, 0);

    for path in [&sh, &planted] {
        let forged = approval_callback(&pool, &agent.id, path.to_str().unwrap()).await;
        answer(&app, &cookie, &agent.id, &forged, "Approve").await;
    }
    assert!(approved(&pool).await.is_empty());
}

async fn agent_row(pool: &sqlx::SqlitePool, command: &str) -> db::Integration {
    let agent = create_test_agent(pool, "owner", None).await;
    let config = json!({"kind": "mcp", "server_target": command, "server_kind": "stdio",
        "status": "connecting", "command": command, "args": []});
    db::create_attached_integration(
        pool,
        &db::NewAttachedIntegration::by_agent("mcp", "spawned", &config.to_string(), &agent.id),
    )
    .await
    .unwrap()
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
    let pool = crate::common::test_pool().await;
    let supervisor = McpSupervisor::new(
        pool.clone(),
        McpSpawnConfig {
            command_policy: Some(McpConfig {
                command_allowlist: Vec::new(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let row = agent_row(&pool, &name).await;
    command_allowlist::add(&pool, bin.to_str().unwrap())
        .await
        .unwrap();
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

    command_allowlist::remove(&pool, bin.to_str().unwrap())
        .await
        .unwrap();
    let removed = spawn(&supervisor, &row, &name).await;
    assert!(
        removed.contains(command_allowlist::REFUSED_MARKER)
            && removed.contains(bin.to_str().unwrap()),
        "{removed}"
    );
    let stored = db::get_integration(&pool, &row.id).await.unwrap().unwrap();
    assert_eq!(stored.config["status"], "error");
    assert!(stored.config["last_error"]
        .as_str()
        .unwrap_or("")
        .starts_with(command_allowlist::REFUSED_MARKER));
}

#[tokio::test]
async fn settings_list_and_remove_round_trip() {
    let (app, pool, cookie) = test_app_authed().await;
    command_allowlist::add(&pool, "/opt/tools/bin/mcp-a")
        .await
        .unwrap();
    let get = |app: axum::Router| {
        let cookie = cookie.clone();
        async move {
            let resp = app
                .oneshot(crate::common::req(
                    Method::GET,
                    "/api/v1/settings/mcp-commands",
                    &cookie,
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            crate::common::body_json(resp).await
        }
    };
    let listed = get(app.clone()).await;
    assert_eq!(listed[0]["path"], "/opt/tools/bin/mcp-a");
    assert!(listed[0]["added_at"].as_i64().unwrap() > 0);

    let remove = |app: axum::Router| {
        let cookie = cookie.clone();
        async move {
            app.oneshot(crate::common::req(
                Method::DELETE,
                "/api/v1/settings/mcp-commands?path=%2Fopt%2Ftools%2Fbin%2Fmcp-a",
                &cookie,
            ))
            .await
            .unwrap()
            .status()
        }
    };
    assert_eq!(remove(app.clone()).await, StatusCode::NO_CONTENT);
    assert_eq!(get(app.clone()).await, json!([]));
    assert_eq!(remove(app).await, StatusCode::NOT_FOUND);
}
