//! Native catalog job: the package runs as the host user in `$WS`. There is no
//! job namespace; the action socket is the only extra capability passed.
use super::*;
use crate::tools::child_process::OwnedProcess;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

const ACTION_FD: i32 = 3;

pub(super) async fn run_job<F>(
    ctx: &ToolContext<'_>,
    package: &Package,
    arguments: &Value,
    broker: impl FnOnce(UnixStream) -> F,
) -> Result<Value, String>
where
    F: Future<Output = Result<(), String>>,
{
    let deadline = deadline(ctx);
    let (Some(ws), Some(shared)) = (ctx.workspace_dir, ctx.shared_dir) else {
        return Err("tool jobs require the caller's private workspace".into());
    };
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|e| format!("tool job workspace unavailable: {e}"))
    };
    let (ws, shared) = (canonical(ws)?, canonical(shared)?);
    if !exposable(ctx, &ws) || !exposable(ctx, &shared) {
        return Err("protected workspace cannot be exposed to a tool job".into());
    }
    if let Some(os) = &package.manifest.requirements.platform {
        let here = std::env::consts::OS;
        if os != here && *os != format!("{here}-{}", std::env::consts::ARCH) {
            return Err(format!("incompatible package platform: {os}"));
        }
    }
    for dependency in &package.manifest.requirements.dependencies {
        if dependency.contains('/') || crate::tools::native_exec::find_on_path(dependency).is_none()
        {
            return Err(format!("missing dependency: {dependency}"));
        }
    }
    if !relative(&package.manifest.entrypoint) {
        return Err("invalid catalog entrypoint".into());
    }
    let input = encode_input(arguments)?;
    let stage = tempfile::Builder::new()
        .prefix("saturn-job-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let package_root = stage.path().join("tool");
    for file in &package.files {
        if !relative(&file.path) {
            return Err("invalid catalog path".into());
        }
        let dest = package_root.join(&file.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, &file.bytes).map_err(|e| e.to_string())?;
        let mode = if file.executable { 0o555 } else { 0o444 };
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))
            .map_err(|e| e.to_string())?;
    }

    let (host, job) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
    host.set_nonblocking(true).map_err(|e| e.to_string())?;
    let action = UnixStream::from_std(host).map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(package_root.join(&package.manifest.entrypoint));
    crate::tools::sandbox::apply_safe_env(
        &mut cmd,
        crate::tools::sandbox::SAFE_ENV_FORWARD_ONESHOT,
    );
    crate::tools::native_exec::confine(&mut cmd, ctx.sandbox);
    cmd.current_dir(&ws)
        .env("WS", &ws)
        .env("SHARED", &shared)
        .env("SATURN_ACTION_FD", ACTION_FD.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false)
        .process_group(0);
    let job_fd = job.as_raw_fd();
    // This closure makes only async-signal-safe calls.
    unsafe {
        cmd.pre_exec(move || {
            let placed = if job_fd == ACTION_FD {
                libc::fcntl(ACTION_FD, libc::F_SETFD, 0)
            } else {
                libc::dup2(job_fd, ACTION_FD)
            };
            if placed < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = OwnedProcess::new(
        cmd.spawn()
            .map_err(|e| format!("tool job launch failed: {e}"))?,
    );
    drop(job);
    let mut stdin = process.take_stdin().ok_or("tool job stdin unavailable")?;
    let stdout = process.take_stdout().ok_or("tool job stdout unavailable")?;
    let stderr = process.take_stderr().ok_or("tool job stderr unavailable")?;

    let result = tokio::time::timeout_at(deadline, async {
        let execute = async {
            let write = async move {
                let res = stdin.write_all(&input).await;
                drop(stdin);
                match res {
                    Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.to_string()),
                    _ => Ok(()),
                }
            };
            // Leader exit ends the job: its group dies so pipes and the
            // action socket reach EOF even if descendants still hold them.
            let exit = async {
                process.wait_exited().await.map_err(|e| e.to_string())?;
                process
                    .finish_capture(true)
                    .await
                    .map_err(|e| e.to_string())
            };
            let (_, out, err, exit) = tokio::try_join!(
                write,
                bounded(stdout, STDOUT, "stdout"),
                bounded(stderr, STDERR, "stderr"),
                exit,
            )?;
            if !exit.success() {
                return Err(format!(
                    "tool exited {exit}: {}",
                    String::from_utf8_lossy(&err)
                ));
            }
            serde_json::from_slice(&out).map_err(|e| format!("invalid tool JSON output: {e}"))
        };
        tokio::try_join!(biased; broker(action), execute).map(|(_, out)| out)
    })
    .await
    .unwrap_or_else(|_| Err("tool job timed out".into()));
    process.terminate_and_reap().await;
    drop(stage);
    result
}
