use super::*;
use crate::db;
use crate::tools::test_rig::{err, gone, ok, Rig};
use crate::tools::{ToolContext, ToolResult};
use serde_json::{json, Value};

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
    rig: Rig,
    root: tempfile::TempDir,
    agent: db::Agent,
    ws: PathBuf,
    shared: PathBuf,
    secret: PathBuf,
}

impl Native {
    async fn new() -> Self {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "native").await;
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
        let rig = Rig::with_config(&pool, config).protecting(&[&secret]);
        Self {
            rig,
            root,
            agent,
            ws,
            shared,
            secret,
        }
    }

    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            workspace_dir: Some(&self.ws),
            shared_dir: Some(&self.shared),
            ..self.rig.ctx(&self.agent.id)
        }
    }

    async fn tool(&self, name: &str, args: Value) -> ToolResult {
        crate::tools::execute_tool(&self.ctx(), name, &args).await
    }
}

/// A one-file tool package whose entrypoint is `script`.
fn package(name: &str, entrypoint: &str, script: &[u8]) -> crate::tool_catalog::Package {
    crate::tool_catalog::Package {
        manifest: crate::tool_catalog::Manifest {
            version: 1,
            name: name.into(),
            description: "probe".into(),
            entrypoint: entrypoint.into(),
            input_schema: json!({}),
            output_schema: json!({}),
            requirements: Default::default(),
        },
        files: vec![crate::tool_catalog::PackageFile {
            path: entrypoint.into(),
            bytes: script.to_vec(),
            executable: true,
        }],
        revision: "r1".into(),
    }
}

#[tokio::test]
async fn native_bash_runs_in_workspace_with_scrubbed_environment() {
    let native = Native::new().await;
    let canary = "SATURN_NATIVE_BASH_CANARY";
    unsafe { std::env::set_var(canary, "leaked") };
    let out = ok(native
        .tool(
            "bash",
            json!({"command": format!(
                "pwd -P; printenv {canary} || echo scrubbed; printf '%s\\n' \"$WS\" \"$SHARED\""
            )}),
        )
        .await);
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
    assert!(err(result).contains("timed out"));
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
    ok(native
        .tool("write_file", json!({"path": inside, "content": "ok"}))
        .await);
    assert_eq!(std::fs::read_to_string(&inside).unwrap(), "ok");

    let secrets = native.secret.join("secrets.env");
    err(native.tool("read_file", json!({"path": secrets})).await);
    err(native
        .tool(
            "write_file",
            json!({"path": native.secret.join("new"), "content": "x"}),
        )
        .await);
    assert!(!native.secret.join("new").exists());

    let alias = native.ws.join("alias");
    std::os::unix::fs::symlink(&native.secret, &alias).unwrap();
    err(native
        .tool("read_file", json!({"path": alias.join("secrets.env")}))
        .await);
    assert!(native.root.path().exists());
}

#[tokio::test]
async fn native_tool_job_runs_as_a_workspace_subprocess() {
    let native = Native::new().await;
    let script = "#!/usr/bin/env bash\nread -r input\nprintf '{\"cwd\":\"%s\",\"ws\":\"%s\",\"fd\":\"%s\",\"input\":%s}' \"$(pwd -P)\" \"$WS\" \"$SATURN_ACTION_FD\" \"$input\"\n";
    let mut package = package("native-probe", "bin/run", script.as_bytes());
    package.manifest.requirements.dependencies = vec!["bash".into()];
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
    native.rig.sandbox = crate::tools::sandbox::SandboxPolicy {
        enabled: true,
        allowed_roots: vec![native.ws.clone(), native.shared.clone()],
    };
    if !landlock_blocks(&native.rig.sandbox, outside.path()) {
        eprintln!("skipping: Landlock is not enforced on this kernel");
        return;
    }
    let target = outside.path().canonicalize().unwrap().join("escape");
    let script = format!(
        "#!/usr/bin/env bash\ntouch '{}'\necho \"{{\\\"touch_exit\\\":$?}}\"\n",
        target.display()
    );
    let package = package("native-escape", "run", script.as_bytes());
    let ctx = native.ctx();
    let out = crate::tools::tool_job::run(&ctx, &package, &json!({}), |_| async { Ok(()) })
        .await
        .expect("sandboxed job runs");
    assert_eq!(out, json!({"touch_exit": 1}));
    assert!(!target.exists());
}

#[tokio::test]
async fn native_tool_job_refuses_a_workspace_symlinked_into_a_protected_dir() {
    let mut native = Native::new().await;
    let link = native.root.path().join("ws-link");
    std::os::unix::fs::symlink(&native.secret, &link).unwrap();
    native.ws = link;
    let package = package("native-link", "run", b"#!/usr/bin/env bash\necho '{}'\n");
    let ctx = native.ctx();
    let error = crate::tools::tool_job::run(&ctx, &package, &json!({}), |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert!(error.contains("protected workspace"), "{error}");
}

#[cfg(target_os = "linux")]
mod recursive_remove {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    async fn remove(n: &Native, path: &str) -> ToolResult {
        n.tool("recursive_remove", json!({"path":path})).await
    }

    #[tokio::test]
    async fn private_cleanup_unlinks_only_literal_entries_and_never_follows_links() {
        let n = Native::new().await;
        let target = n.ws.join("repo/target");
        fs::create_dir_all(target.join("deep")).unwrap();
        fs::write(target.join("deep/out"), "build").unwrap();
        let outside = n.shared.join("canary");
        fs::write(&outside, "keep").unwrap();
        symlink(&n.shared, target.join("link")).unwrap();
        symlink(&n.shared, n.ws.join("alias")).unwrap();
        for name in ["*", "keep"] {
            fs::write(n.ws.join(name), "literal").unwrap();
        }
        err(remove(&n, "alias/canary").await);
        if !crate::tools::recursive_remove_available() {
            err(remove(&n, "repo/target").await);
            assert!(target.exists());
            return;
        }
        for path in ["*", "alias", "repo/target", "repo/target", "missing/child"] {
            ok(remove(&n, path).await);
            assert!(n.ws.join(path).symlink_metadata().is_err());
        }
        assert!(n.ws.join("repo").is_dir());
        assert!(n.ws.join("keep").is_file());
        assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
    }

    #[tokio::test]
    async fn private_cleanup_rejects_root_escape_protected_borrowed_and_dead_workspaces() {
        let mut n = Native::new().await;
        let keep = n.ws.join("keep");
        fs::write(&keep, "keep").unwrap();
        for path in [
            "",
            ".",
            "./.",
            "..",
            "dir/../keep",
            "keep\0",
            keep.to_str().unwrap(),
        ] {
            err(remove(&n, path).await);
        }
        err(n
            .tool("recursive_remove", json!({"path":"keep", "force":true}))
            .await);
        let vault = n.ws.join("build/vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("data"), "keep").unwrap();
        n.rig = n.rig.protecting(&[&vault]);
        err(remove(&n, "build").await);
        err(remove(&n, "build/vault/data").await);
        err(remove(&n, "keep").await);
        n.rig.protected = Default::default();
        let mut ctx = n.ctx();
        let args = json!({"path":"keep"});
        ctx.ephemeral_parent_id = Some("parent");
        err(crate::tools::execute_tool(&ctx, "recursive_remove", &args).await);
        ctx.ephemeral_parent_id = None;
        ctx.workspace_dir = Some(&n.shared);
        err(crate::tools::execute_tool(&ctx, "recursive_remove", &args).await);
        n.rig.config.workspace.enabled = false;
        err(remove(&n, "keep").await);
        n.rig.config.workspace.enabled = true;
        let moved = n.shared.join("moved");
        fs::rename(&n.ws, &moved).unwrap();
        err(remove(&n, "keep").await);
        symlink(&moved, &n.ws).unwrap();
        err(remove(&n, "keep").await);
        fs::remove_file(&n.ws).unwrap();
        fs::rename(&moved, &n.ws).unwrap();
        db::force_terminate_agent(&n.rig.pool, &n.agent.id)
            .await
            .unwrap();
        err(remove(&n, "keep").await);
        assert_eq!(fs::read_to_string(keep).unwrap(), "keep");
        assert_eq!(fs::read_to_string(vault.join("data")).unwrap(), "keep");
    }

    #[tokio::test]
    async fn private_cleanup_kernel_rejects_parent_moved_after_final_check() {
        if !crate::tools::recursive_remove_available() {
            return;
        }
        for whole_workspace in [false, true] {
            let n = Native::new().await;
            let dir = n.ws.join("build");
            let moved = n.shared.join("moved");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("canary"), "keep").unwrap();
            let (go, wait) = std::sync::mpsc::channel();
            let dest = moved.clone();
            let dir = if whole_workspace { n.ws.clone() } else { dir };
            let swap = std::thread::spawn(move || {
                wait.recv().unwrap();
                fs::rename(dir, dest).unwrap();
            });
            crate::tools::agent_fs::seam::before(
                "before_unlink",
                &n.ws.join("build/canary"),
                move || {
                    go.send(()).unwrap();
                    swap.join().unwrap();
                },
            );
            err(remove(&n, "build").await);
            let moved = if whole_workspace {
                moved.join("build")
            } else {
                moved
            };
            assert_eq!(fs::read_to_string(moved.join("canary")).unwrap(), "keep");
        }
    }
}
