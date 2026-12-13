//! Open the existing local web client without tying stack lifetime to the UI.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{ensure, Context, Result};

use crate::{config::Config, secrets::Secrets};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    None,
    Desktop,
    Browser,
}

impl View {
    pub fn resolve(no_open: bool, browser: bool) -> Self {
        let wsl = is_wsl();
        if !should_open_browser(no_open, |k| std::env::var(k).ok(), wsl) {
            Self::None
        } else if browser || wsl {
            Self::Browser
        } else {
            Self::Desktop
        }
    }

    pub fn show(self, cfg: &Config, secrets: &Secrets) -> Result<()> {
        if self == Self::None {
            return Ok(());
        }
        ensure!(
            crate::health::wait_healthy(
                Ipv4Addr::LOCALHOST,
                cfg.port,
                "/health",
                Duration::from_secs(15),
                Duration::from_millis(250)
            ),
            "Saturn isn't ready — rerun the launcher to reconnect"
        );
        let url = format!("{}#operator={}", cfg.app_url(), secrets.operator_token);
        if self == Self::Desktop {
            match launch_window(&url) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    eprintln!("Saturn window unavailable ({error}); opening the system browser")
                }
            }
        }
        open::that_detached(url).map_err(|_| anyhow::anyhow!("could not start the system browser"))
    }

    /// Linux VM boot enters a user namespace. Keep UI launch on the host.
    pub fn before_userns<'a>(
        self,
        cfg: &'a Config,
        secrets: &'a Secrets,
        lock: Option<&std::fs::File>,
    ) -> Result<Opener<'a>> {
        if !cfg!(target_os = "linux") || self == Self::None {
            return Ok(Opener::Direct(self, cfg, secrets));
        }
        let (tx, mut rx) = UnixStream::pair()?;
        // SAFETY: the launcher is still single-threaded before VM boot.
        match unsafe { libc::fork() } {
            0 => {
                drop(tx);
                if let Some(file) = lock {
                    // SAFETY: the child exits without unwinding the caller.
                    unsafe { libc::close(file.as_raw_fd()) };
                }
                let mut byte = [0];
                if rx.read_exact(&mut byte).is_ok() {
                    if let Err(err) = self.show(cfg, secrets) {
                        eprintln!("{err}");
                    }
                }
                std::process::exit(0);
            }
            -1 => Err(std::io::Error::last_os_error()).context("starting desktop opener"),
            _ => Ok(Opener::Detached(tx)),
        }
    }
}

pub enum Opener<'a> {
    Direct(View, &'a Config, &'a Secrets),
    Detached(UnixStream),
}

impl Opener<'_> {
    pub fn ready(mut self) -> Result<()> {
        match &mut self {
            Self::Direct(view, cfg, secrets) => view.show(cfg, secrets),
            Self::Detached(tx) => Ok(tx.write_all(&[1])?),
        }
    }
}

impl Drop for Opener<'_> {
    fn drop(&mut self) {
        if let Self::Detached(tx) = self {
            // Wake the opener even if a failed VM inherited the descriptor.
            let _ = tx.shutdown(Shutdown::Write);
        }
    }
}

fn launch_window(url: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let bin = exe.parent().context("missing launcher directory")?;
    ensure!(bin.ends_with("bin"), "unpackaged launcher");
    let libexec = bin
        .parent()
        .context("missing package directory")?
        .join("libexec");
    let helper = if cfg!(target_os = "macos") {
        libexec.join("Saturn.app/Contents/MacOS/Saturn")
    } else {
        libexec.join("saturn-window")
    };
    start(&helper, url)
}

fn start(helper: &Path, url: &str) -> Result<()> {
    let (mut reply, output) = UnixStream::pair()?;
    reply.set_read_timeout(Some(Duration::from_secs(15)))?;
    let mut child = Command::new(helper)
        .arg("--window")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(output))
        .stderr(Stdio::null())
        .spawn()?;
    // The operator fragment belongs on a private pipe, never argv or env.
    let mut ack = [0; 6];
    let sent = writeln!(child.stdin.take().unwrap(), "{url}");
    if sent.is_ok() && reply.read_exact(&mut ack).is_ok() && &ack == b"READY\n" {
        return Ok(());
    }
    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!("window failed to start")
}

/// Whether to attempt a browser open: not when suppressed (`--no-open`,
/// `SATURN_NO_OPEN`) or on headless Linux. WSL is exempt from the headless
/// guard: the `open` crate launches the Windows host browser there.
fn should_open_browser(
    no_open_flag: bool,
    get_env: impl Fn(&str) -> Option<String>,
    wsl: bool,
) -> bool {
    if no_open_flag {
        return false;
    }
    if get_env("SATURN_NO_OPEN").is_some() {
        return false;
    }
    if cfg!(target_os = "linux")
        && !wsl
        && get_env("DISPLAY").is_none()
        && get_env("WAYLAND_DISPLAY").is_none()
    {
        return false;
    }
    true
}

/// Detect WSL by the kernel release string, which carries "microsoft" under WSL1
/// and WSL2. Read at call time (cheap, one tiny proc read); non-Linux/absent file
/// reads as not-WSL.
fn is_wsl() -> bool {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.to_ascii_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn no_open_flag_suppresses() {
        assert!(!should_open_browser(
            true,
            env_from(&[("DISPLAY", ":0")]),
            false
        ));
    }

    #[test]
    fn env_escape_suppresses() {
        assert!(!should_open_browser(
            false,
            env_from(&[("DISPLAY", ":0"), ("SATURN_NO_OPEN", "1")]),
            false
        ));
        // Presence is what counts, even an empty value.
        assert!(!should_open_browser(
            false,
            env_from(&[("DISPLAY", ":0"), ("SATURN_NO_OPEN", "")]),
            false
        ));
        // SATURN_NO_OPEN wins even on WSL.
        assert!(!should_open_browser(
            false,
            env_from(&[("SATURN_NO_OPEN", "1")]),
            true
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headless_linux_skips() {
        assert!(!should_open_browser(false, env_from(&[]), false));
        // Either display var present → not headless.
        assert!(should_open_browser(
            false,
            env_from(&[("DISPLAY", ":0")]),
            false
        ));
        assert!(should_open_browser(
            false,
            env_from(&[("WAYLAND_DISPLAY", "wayland-0")]),
            false
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_without_display_still_opens() {
        // WSL (no WSLg) lacks DISPLAY/WAYLAND but the open crate launches the
        // Windows host browser, so the headless guard must not suppress it.
        assert!(should_open_browser(false, env_from(&[]), true));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_ignores_display() {
        // No headless guard off Linux: macOS/Windows always have a GUI session.
        assert!(should_open_browser(false, env_from(&[]), false));
    }
}
