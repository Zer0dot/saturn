//! Pidfile-based lifecycle for the single microVM instance.
//!
//! `boot` forks a child that becomes the VM and records its PID here; `status`,
//! `down`, and the boot-time "already running?" check all read it. A PID we
//! wrote ourselves avoids comm-matching, which libkrun's mid-boot process
//! rename makes ambiguous.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

/// Record the VM child's PID plus its process start-time, as `"<pid> <start>"`.
/// The start-time is the identity guard against PID reuse: a recorded PID that,
/// when later probed, has a *different* start-time is a recycled PID belonging to
/// some unrelated process — not our VM. Called from the libkrun boot path.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn write(pid_file: &Path, pid: i32) -> Result<()> {
    if let Some(parent) = pid_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let start = start_time(pid).unwrap_or(0);
    fs::write(pid_file, format!("{pid} {start}"))
        .with_context(|| format!("writing pidfile {}", pid_file.display()))
}

/// The recorded `(pid, start_time)` pair, when present and well-formed. A
/// malformed file reads as `None` (treated as "not running") rather than
/// erroring the whole command.
fn read_entry(pid_file: &Path) -> Option<(i32, u64)> {
    let body = fs::read_to_string(pid_file).ok()?;
    let mut it = body.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let start = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((pid, start))
}

/// The PID iff a process by that PID is alive *and* is our VM (start-time still
/// matches what we recorded). A recycled PID — same number, different process —
/// reads as `None`, so `is_running` won't false-positive and `shutdown` won't
/// SIGTERM an unrelated process. `start == 0` (start-time unavailable when
/// recorded, e.g. non-Linux) falls back to liveness only.
pub fn running_pid(pid_file: &Path) -> Option<i32> {
    let (pid, recorded) = read_entry(pid_file)?;
    if !is_alive(pid) {
        return None;
    }
    if recorded != 0 && start_time(pid) != Some(recorded) {
        return None;
    }
    Some(pid)
}

/// Process start-time (kernel clock ticks since boot) from `/proc/<pid>/stat`
/// field 22. The field sits after the `comm` field, which may itself contain
/// spaces and parens, so parse from the last `)`. Linux-only; `None` elsewhere
/// (the identity guard then degrades to plain liveness — revisited for macOS).
#[cfg(target_os = "linux")]
fn start_time(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the last ')': index 0 = state (field 3) … so starttime
    // (field 22) is index 19.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
fn start_time(_pid: i32) -> Option<u64> {
    None
}

/// Whether `pid` names a live process. `kill(pid, 0)` sends no signal but still
/// does the permission/existence check: `Ok` or `EPERM` ⇒ alive, `ESRCH` ⇒ gone.
pub fn is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 has no memory effects; it only probes existence.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().next())
                .map(str::to_owned)
        })
        .is_some_and(|state| matches!(state.as_str(), "Z" | "X"))
    {
        return false;
    }
    true
}

/// Stop the VM process and **wait until it's actually gone** before returning, so
/// a following `up` doesn't race a still-bound port. SIGTERM first; if libkrun
/// hasn't exited within the grace window, escalate to SIGKILL. Idempotent.
pub fn terminate(pid: i32) -> Result<()> {
    if !is_alive(pid) {
        return Ok(());
    }
    signal(pid, libc::SIGTERM);
    if wait_gone(pid, Duration::from_secs(5)) {
        return Ok(());
    }
    // Didn't honor SIGTERM — force it and give the port a moment to release.
    signal(pid, libc::SIGKILL);
    anyhow::ensure!(
        wait_gone(pid, Duration::from_secs(3)),
        "process {pid} did not stop after SIGKILL"
    );
    Ok(())
}

/// Send `sig`, treating "already gone" as success.
fn signal(pid: i32, sig: i32) {
    // SAFETY: signalling a pid we recorded; no memory effects.
    unsafe { libc::kill(pid, sig) };
}

/// Poll until `pid` is no longer alive or `timeout` elapses; returns whether it
/// exited.
fn wait_gone(pid: i32, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if !is_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !is_alive(pid)
}

/// Remove the pidfile, ignoring its absence.
pub fn clear(pid_file: &Path) {
    let _ = fs::remove_file(pid_file);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("selfhost-proc-test-{}", hex::encode(s)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_pid_and_start() {
        let p = scratch().join("vm.pid");
        write(&p, 4242).unwrap();
        let (pid, _start) = read_entry(&p).unwrap();
        assert_eq!(pid, 4242);
    }

    #[test]
    fn malformed_pidfile_reads_as_none() {
        let p = scratch().join("vm.pid");
        fs::write(&p, "not-a-pid").unwrap();
        assert_eq!(read_entry(&p), None);
        assert_eq!(read_entry(Path::new("/nonexistent/vm.pid")), None);
    }

    #[test]
    fn running_pid_matches_our_live_process() {
        // Recording our own PID round-trips through the identity check: same PID,
        // same start-time ⇒ "running".
        let p = scratch().join("vm.pid");
        write(&p, std::process::id() as i32).unwrap();
        assert_eq!(running_pid(&p), Some(std::process::id() as i32));
    }

    #[test]
    fn running_pid_rejects_a_reused_pid() {
        // Our PID is alive, but a *wrong* recorded start-time means the number was
        // recycled from a since-exited VM — must not report running / be signalled.
        let p = scratch().join("vm.pid");
        fs::write(&p, format!("{} 1", std::process::id())).unwrap();
        assert_eq!(
            running_pid(&p),
            None,
            "start-time mismatch must read as not-ours"
        );
    }

    #[test]
    fn running_pid_none_for_dead_pid() {
        let p = scratch().join("vm.pid");
        fs::write(&p, "2000000000 0").unwrap();
        assert_eq!(running_pid(&p), None);
    }

    #[test]
    fn current_process_is_alive_bogus_pid_is_not() {
        // Our own PID is necessarily alive; a huge PID almost certainly isn't.
        assert!(is_alive(std::process::id() as i32));
        assert!(!is_alive(0));
        assert!(!is_alive(2_000_000_000));
    }

    #[test]
    fn terminate_a_dead_pid_is_ok() {
        // Idempotent: SIGTERM to an already-gone PID must not error.
        terminate(2_000_000_000).unwrap();
    }

    #[test]
    fn clear_is_idempotent() {
        let p = scratch().join("vm.pid");
        write(&p, 1).unwrap();
        clear(&p);
        clear(&p); // absent now — still fine
        assert_eq!(read_entry(&p), None);
    }
}
