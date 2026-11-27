use super::*;
use crate::db;
use crate::tools::{ToolContext, ToolResult};
use serde_json::{json, Value};
use std::time::Duration;

#[test]
fn bash_resolves_from_path_to_an_executable() {
    let bash = bash().expect("test hosts provide bash on PATH");
    assert!(bash.is_absolute());
    assert!(bash.ends_with("bash"));
}

#[test]
fn missing_programs_are_not_found() {
    assert!(find_on_path("saturn-definitely-not-a-program").is_none());
}

/// Host-user tool context: no bash user, no namespace, real temp workspace.
struct Native {
    _db: tempfile::TempDir,
    root: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    agent: db::Agent,
    config: crate::Config,
    tiers: crate::config::ResolvedTiers,
    events: tokio::sync::broadcast::Sender<crate::events::SystemEvent>,
    protected: crate::tools::protected::ProtectedPaths,
    key: crate::credentials::CredentialKey,
    mcp: crate::mcp::McpSupervisor,
    interrupts: crate::InterruptMap,
    parked: crate::skills::sync_wait::SyncParked,
    watchers: crate::watcher::WatcherRuntime,
    sandbox: crate::tools::sandbox::SandboxPolicy,
    namespaces: std::collections::HashMap<String, (String, String)>,
    ws: PathBuf,
    shared: PathBuf,
    secret: PathBuf,
}

impl Native {
    async fn new() -> Self {
        let db_dir = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(db_dir.path().join("native.db"))
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "native", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap().join("workspace");
        let ws = workspace.join("agents").join(&agent.id);
        let shared = workspace.join("shared");
        let secret = root.path().canonicalize().unwrap().join("launcher-state");
        for dir in [&ws, &shared, &secret] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(secret.join("secrets.env"), "TOKEN=hunter2\n").unwrap();
        let mut config = crate::Config::default();
        config.workspace.enabled = true;
        config.workspace.root = workspace.to_string_lossy().into_owned();
        config.tools.bash.yield_ms = 30_000;
        config.uploads.dir = root.path().join("uploads").to_string_lossy().into_owned();
        let protected = crate::tools::protected::ProtectedPaths::from_config(&[secret
            .to_string_lossy()
            .into_owned()]);
        Self {
            tiers: config.resolve_tiers().unwrap(),
            events: tokio::sync::broadcast::channel(16).0,
            key: crate::credentials::CredentialKey::from_secret("synthetic native test key"),
            mcp: crate::mcp::McpSupervisor::new(pool.clone(), Default::default()),
            interrupts: Default::default(),
            parked: crate::skills::sync_wait::new_parked(),
            watchers: crate::watcher::WatcherRuntime::new(),
            sandbox: Default::default(),
            namespaces: Default::default(),
            _db: db_dir,
            root,
            pool,
            agent,
            config,
            protected,
            ws,
            shared,
            secret,
        }
    }

    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            pool: &self.pool,
            agent_id: &self.agent.id,
            config: &self.config.tools,
            workspace: &self.config.workspace,
            limits: &self.config.limits,
            skills: &self.config.skills,
            mcp_config: &self.config.mcp,
            api: &self.config.api,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected,
            uploads_dir: &self.config.uploads.dir,
            injected_integrations: &[],
            resolved_tiers: &self.tiers,
            workspace_dir: Some(&self.ws),
            shared_dir: Some(&self.shared),
            github: None,
            github_config: &self.config.github,
            credential_key: &self.key,
            mcp: &self.mcp,
            demos: Default::default(),
            mcp_namespace_map: &self.namespaces,
            ephemeral_parent_id: None,
            is_skill_scout: false,
            interrupt_map: &self.interrupts,
            sync_parked: &self.parked,
            watcher_runtime: &self.watchers,
        }
    }

    async fn tool(&self, name: &str, args: Value) -> ToolResult {
        crate::tools::execute_tool(&self.ctx(), name, &args).await
    }
}

fn success(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("tool failed: {error}"),
        ToolResult::SuccessWithBinary(..) => panic!("unexpected binary result"),
    }
}

fn error(result: ToolResult) -> String {
    match result {
        ToolResult::Error(error) => error,
        _ => panic!("tool unexpectedly succeeded"),
    }
}

async fn gone(pid: i32) -> bool {
    for _ in 0..150 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn native_bash_runs_in_workspace_with_scrubbed_environment() {
    let native = Native::new().await;
    let canary = "SATURN_NATIVE_BASH_CANARY";
    unsafe { std::env::set_var(canary, "leaked") };
    let out = success(
        native
            .tool(
                "bash",
                json!({"command": format!(
                    "pwd -P; printenv {canary} || echo scrubbed; printf '%s\\n' \"$WS\" \"$SHARED\""
                )}),
            )
            .await,
    );
    unsafe { std::env::remove_var(canary) };
    assert_eq!(out["exit_code"], 0, "{out}");
    let lines: Vec<_> = out["stdout"].as_str().unwrap().lines().collect();
    assert_eq!(
        lines,
        [
            native.ws.to_str().unwrap(),
            "scrubbed",
            native.ws.to_str().unwrap(),
            native.shared.to_str().unwrap(),
        ]
    );
}

#[tokio::test]
async fn native_bash_timeout_kills_the_whole_process_group() {
    let native = Native::new().await;
    let pidfile = native.ws.join("grandchild.pid");
    let result = native
        .tool(
            "bash",
            json!({
                "command": format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
                "timeout_ms": 400,
            }),
        )
        .await;
    assert!(error(result).contains("timed out"));
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(gone(pid).await, "grandchild {pid} survived the group kill");
}

#[tokio::test]
async fn native_file_tools_allow_the_workspace_and_deny_protected_paths() {
    let native = Native::new().await;
    let inside = native.ws.join("notes.txt");
    success(
        native
            .tool("write_file", json!({"path": inside, "content": "ok"}))
            .await,
    );
    assert_eq!(std::fs::read_to_string(&inside).unwrap(), "ok");

    let secrets = native.secret.join("secrets.env");
    error(native.tool("read_file", json!({"path": secrets})).await);
    error(
        native
            .tool(
                "write_file",
                json!({"path": native.secret.join("new"), "content": "x"}),
            )
            .await,
    );
    assert!(!native.secret.join("new").exists());

    let alias = native.ws.join("alias");
    std::os::unix::fs::symlink(&native.secret, &alias).unwrap();
    error(
        native
            .tool("read_file", json!({"path": alias.join("secrets.env")}))
            .await,
    );
    assert!(native.root.path().exists());
}

#[tokio::test]
async fn native_tool_job_runs_as_a_workspace_subprocess() {
    let native = Native::new().await;
    let script = "#!/usr/bin/env bash\nread -r input\nprintf '{\"cwd\":\"%s\",\"ws\":\"%s\",\"fd\":\"%s\",\"input\":%s}' \"$(pwd -P)\" \"$WS\" \"$SATURN_ACTION_FD\" \"$input\"\n";
    let package = crate::tool_catalog::Package {
        manifest: crate::tool_catalog::Manifest {
            version: 1,
            name: "native-probe".into(),
            description: "probe".into(),
            entrypoint: "bin/run".into(),
            input_schema: json!({}),
            output_schema: json!({}),
            requirements: crate::tool_catalog::Requirements {
                platform: None,
                dependencies: vec!["bash".into()],
            },
        },
        files: vec![crate::tool_catalog::PackageFile {
            path: "bin/run".into(),
            bytes: script.as_bytes().to_vec(),
            executable: true,
        }],
        revision: "r1".into(),
    };
    let ctx = native.ctx();
    let out = crate::tools::tool_job::run(&ctx, &package, &json!({"n": 7}), |stream| async move {
        let mut stream = stream;
        let mut buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .expect("native tool job runs");
    assert_eq!(
        out,
        json!({
            "cwd": native.ws,
            "ws": native.ws,
            "fd": "3",
            "input": {"n": 7},
        })
    );

    let mut missing = package.clone();
    missing.manifest.requirements.dependencies = vec!["saturn-no-such-dependency".into()];
    let err = crate::tools::tool_job::run(&ctx, &missing, &json!({}), |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert!(err.contains("missing dependency"), "{err}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandboxed_native_tool_job_cannot_write_outside_allowed_roots() {
    let mut native = Native::new().await;
    let outside = tempfile::tempdir_in(".").unwrap();
    native.sandbox = crate::tools::sandbox::SandboxPolicy {
        enabled: true,
        allowed_roots: vec![native.ws.clone(), native.shared.clone()],
    };
    if !landlock_blocks(&native.sandbox, outside.path()) {
        eprintln!("skipping: Landlock is not enforced on this kernel");
        return;
    }
    let target = outside.path().canonicalize().unwrap().join("escape");
    let script = format!(
        "#!/usr/bin/env bash\ntouch '{0}' 2>/dev/null\nif [ -e '{0}' ]; then echo '{{\"escaped\":true}}'; else echo '{{\"escaped\":false}}'; fi\n",
        target.display()
    );
    let package = crate::tool_catalog::Package {
        manifest: crate::tool_catalog::Manifest {
            version: 1,
            name: "native-escape".into(),
            description: "probe".into(),
            entrypoint: "run".into(),
            input_schema: json!({}),
            output_schema: json!({}),
            requirements: Default::default(),
        },
        files: vec![crate::tool_catalog::PackageFile {
            path: "run".into(),
            bytes: script.into_bytes(),
            executable: true,
        }],
        revision: "r1".into(),
    };
    let ctx = native.ctx();
    let out = crate::tools::tool_job::run(&ctx, &package, &json!({}), |_| async { Ok(()) })
        .await
        .expect("sandboxed job runs");
    assert_eq!(out, json!({"escaped": false}));
    assert!(!target.exists());
}

#[tokio::test]
async fn native_tool_job_refuses_a_workspace_symlinked_into_a_protected_dir() {
    let mut native = Native::new().await;
    let link = native.root.path().join("ws-link");
    std::os::unix::fs::symlink(&native.secret, &link).unwrap();
    native.ws = link;
    let package = crate::tool_catalog::Package {
        manifest: crate::tool_catalog::Manifest {
            version: 1,
            name: "native-link".into(),
            description: "probe".into(),
            entrypoint: "run".into(),
            input_schema: json!({}),
            output_schema: json!({}),
            requirements: Default::default(),
        },
        files: vec![crate::tool_catalog::PackageFile {
            path: "run".into(),
            bytes: b"#!/usr/bin/env bash\necho '{}'\n".to_vec(),
            executable: true,
        }],
        revision: "r1".into(),
    };
    let ctx = native.ctx();
    let error = crate::tools::tool_job::run(&ctx, &package, &json!({}), |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert!(error.contains("protected workspace"), "{error}");
}
