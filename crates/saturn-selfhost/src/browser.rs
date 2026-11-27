//! Best-effort browser auto-open once the guest is healthy.
//!
//! Opening the URL is a convenience, never a requirement: `up` must never hang or
//! fail because a browser launcher is missing, headless, or wedged. The opener is
//! a detached forked child, and every failure path just leaves the (already
//! printed) URL for the user.

use std::net::Ipv4Addr;
use std::time::Duration;

/// Health-poll budget for the detached opener — matches the boot health wait, so
/// the browser opens as soon as the guest answers and the child gives up if boot
/// never completes (rather than opening onto a dead port).
const OPEN_TIMEOUT: Duration = Duration::from_secs(2100);
const OPEN_INTERVAL: Duration = Duration::from_secs(2);

/// Open `url` once `port` answers `/health`, unless suppressed or headless.
///
/// Must be called BEFORE the caller enters the uid-0 user namespace: it forks a
/// child while we're still the real user, and that child does the open. Inside
/// the namespace the process is uid 0, and browsers refuse to launch as root — so
/// a post-namespace open would silently fail. The child waits for health then
/// opens; the parent returns immediately and goes on to boot the VM.
/// `lock` is closed in the child so only the stack keeps the `up` lock.
pub fn open_when_healthy(
    url: &str,
    bind: Ipv4Addr,
    port: u16,
    no_open_flag: bool,
    lock: Option<&std::fs::File>,
) {
    use std::os::fd::AsRawFd;
    let lock_fd = lock.map(|f| f.as_raw_fd());
    if !should_open_browser(no_open_flag, |k| std::env::var(k).ok(), is_wsl()) {
        return;
    }
    // SAFETY: called before any tokio runtime or the namespace switch, so the
    // process is single-threaded here; the child only polls + opens, then exits.
    match unsafe { libc::fork() } {
        0 => {
            if let Some(fd) = lock_fd {
                // SAFETY: closes the child's copy only; the parent's stays open.
                unsafe { libc::close(fd) };
            }
            if crate::health::wait_healthy(bind, port, "/health", OPEN_TIMEOUT, OPEN_INTERVAL) {
                let _ = open::that_detached(url);
            }
            std::process::exit(0);
        }
        -1 => eprintln!("couldn't start a browser opener — rerun the launcher to reconnect"),
        _ => {}
    }
}

/// Whether to attempt a browser open. False when explicitly suppressed
/// (`--no-open` or `SATURN_NO_OPEN`), or on a headless Linux box (no `DISPLAY`
/// and no `WAYLAND_DISPLAY` — an SSH/server session where spawning xdg-open is
/// pointless noise). WSL is exempt from the headless guard: the `open` crate
/// launches the Windows host browser there even with no X/Wayland display (no
/// WSLg). Pure: takes an env accessor and the WSL flag so the truth table is
/// testable.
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
