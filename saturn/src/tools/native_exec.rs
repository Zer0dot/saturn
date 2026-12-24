//! Host-user process helpers for the native execution domain.

#[cfg(target_os = "linux")]
pub(crate) mod display;

use std::path::{Path, PathBuf};

/// First executable `name` on the Saturn process PATH.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// The host's `bash`, resolved the way the user's own terminal would.
pub(crate) fn bash() -> Result<PathBuf, String> {
    find_on_path("bash").ok_or_else(|| "bash was not found on PATH".into())
}

/// A currently free host loopback port.
pub(crate) fn unused_port() -> Result<u16, String> {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|e| e.to_string())
}

/// Applies the Landlock write policy to a child before exec; a no-op off Linux.
pub(crate) fn confine(cmd: &mut tokio::process::Command, sandbox: &super::sandbox::SandboxPolicy) {
    #[cfg(target_os = "linux")]
    if sandbox.enabled {
        let policy = sandbox.clone();
        unsafe {
            cmd.pre_exec(move || {
                super::sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (cmd, sandbox);
}

/// Start `command` with `$PORT` as the leader of its own process group.
pub(crate) fn spawn_app(
    command: &str,
    working_dir: Option<&Path>,
    port: u16,
    sandbox: &super::sandbox::SandboxPolicy,
) -> Result<tokio::process::Child, String> {
    #[cfg(target_os = "linux")]
    if super::agent_ns::is_native() {
        display::check_shell(command, false)?;
    }
    let mut cmd = tokio::process::Command::new(bash()?);
    cmd.arg("-c").arg(command);
    confine(&mut cmd, sandbox);
    super::sandbox::apply_safe_env(&mut cmd, super::sandbox::SAFE_ENV_FORWARD_MCP);
    cmd.env("PORT", port.to_string());
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    // The caller owns group termination before reaping (OwnedProcess).
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(false)
        .process_group(0);
    cmd.spawn().map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "native_exec/tests.rs"]
mod tests;

/// True when a Landlock-confined child really cannot create `outside/probe`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn landlock_blocks(sandbox: &super::sandbox::SandboxPolicy, outside: &Path) -> bool {
    use std::os::unix::process::CommandExt;
    let probe = outside.join("probe");
    let policy = sandbox.clone();
    let mut cmd = std::process::Command::new(bash().unwrap());
    cmd.arg("-c").arg(format!("touch '{}'", probe.display()));
    unsafe {
        cmd.pre_exec(move || {
            super::sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
        });
    }
    let _ = cmd.output();
    !probe.exists()
}
