//! Pidfile-based lifecycle for the single microVM instance.
//!
//! `boot` records the VM child's PID here; `status`, `down`, and the
//! already-running check read it. libkrun renames the process mid-boot, so
//! comm-matching would be ambiguous.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

/// Record the VM child's PID plus its start-time, as `"<pid> <start>"`. The
/// start-time is the identity guard against PID reuse.
#[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
pub fn write(pid_file: &Path, pid: i32) -> Result<()> {
    write_entry(pid_file, pid, "")
}

/// A bare desktop relaunch must use the running stack's actual port.
pub fn write_app(pid_file: &Path, pid: i32, port: u16) -> Result<()> {
    write_entry(pid_file, pid, &format!(" {port}"))
}

pub fn app_port(pid_file: &Path) -> Result<Option<u16>> {
    let body = fs::read_to_string(pid_file)?;
    body.split_whitespace()
        .nth(2)
        .map(str::parse)
        .transpose()
        .context("invalid app port in pidfile")
}

fn write_entry(pid_file: &Path, pid: i32, suffix: &str) -> Result<()> {
    if let Some(parent) = pid_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let start = start_time(pid).unwrap_or(0);
    fs::write(pid_file, format!("{pid} {start}{suffix}"))
        .with_context(|| format!("writing pidfile {}", pid_file.display()))
}

/// The recorded `(pid, start_time)` pair, when present and well-formed. A
/// malformed file reads as `None` (treated as "not running") rather than
/// erroring the whole command.
pub fn read_entry(pid_file: &Path) -> Option<(i32, u64)> {
    let body = fs::read_to_string(pid_file).ok()?;
    let mut it = body.split_whitespace();
    let pid = it.next()?.parse().ok()?;
    let start = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((pid, start))
}

/// The PID iff that process is alive *and* its start-time matches the record,
/// so a recycled PID reads as `None` and is never signalled. `start == 0`
/// (start-time unavailable when recorded) falls back to liveness only.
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

/// Process start-time (clock ticks since boot) from `/proc/<pid>/stat` field
/// 22, parsed from the last `)` since `comm` may hold spaces and parens.
#[cfg(target_os = "linux")]
pub(crate) fn start_time(pid: i32) -> Option<u64> {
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

#[cfg(target_os = "macos")]
fn process_info(pid: i32) -> Option<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the kernel initializes exactly one proc_bsdinfo on full success.
    unsafe {
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (n == size).then(|| info.assume_init())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn start_time(pid: i32) -> Option<u64> {
    let info = process_info(pid)?;
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn start_time(_pid: i32) -> Option<u64> {
    None
}

/// Threads left in `pid`'s group; a zombie leader keeps its fds while >1.
#[cfg(target_os = "linux")]
fn thread_count(pid: i32) -> usize {
    fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |d| d.count())
}

/// Live processes with an open descriptor on `path`.
#[cfg(target_os = "linux")]
pub fn fd_holders(path: &Path) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let pids = entries.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok());
    pids.filter(|pid| {
        fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
            fds.filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
                .any(|target| target == path)
        })
    })
    .collect()
}

#[cfg(not(target_os = "linux"))]
pub fn fd_holders(_path: &Path) -> Vec<i32> {
    Vec::new()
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
        && thread_count(pid) <= 1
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

/// Stop everything in session `sid` started no earlier than `min_start` (the
/// recorded leader start-time), leader alive or not: SIGTERM, then SIGKILL.
pub fn terminate_session(sid: i32, min_start: u64) -> Result<()> {
    anyhow::ensure!(sid > 1, "refusing to signal session {sid}");
    signal_session(sid, min_start, libc::SIGTERM);
    if wait_session_gone(sid, min_start, Duration::from_secs(10)) {
        return Ok(());
    }
    signal_session(sid, min_start, libc::SIGKILL);
    anyhow::ensure!(
        wait_session_gone(sid, min_start, Duration::from_secs(3)),
        "native session {sid} did not stop after SIGKILL"
    );
    Ok(())
}

/// SIGKILL every other process in our own session `sid` except `me`.
pub fn kill_session_members(sid: i32, me: i32) {
    for pid in session_members(sid, 0) {
        if pid != me {
            signal(pid, libc::SIGKILL);
        }
    }
}

fn signal_session(sid: i32, min_start: u64, sig: i32) {
    for pid in session_members(sid, min_start) {
        signal(pid, sig);
    }
    // SAFETY: signalling the group setsid created; no memory effects.
    unsafe { libc::kill(-sid, sig) };
}

fn wait_session_gone(sid: i32, min_start: u64, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if session_members(sid, min_start).is_empty() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Live (non-zombie) processes in session `sid` started at or after
/// `min_start`; agents start their own process groups, so group signals alone
/// would miss them, and the start-time bound skips a reused session id.
#[cfg(target_os = "linux")]
pub fn session_members(sid: i32, min_start: u64) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some((_, fields)) = stat.rsplit_once(')') else {
                return false;
            };
            let fields: Vec<&str> = fields.split_whitespace().collect();
            let start = fields.get(19).and_then(|s| s.parse::<u64>().ok());
            !matches!(fields.first(), Some(&"Z") | Some(&"X") | None)
                && fields.get(3).and_then(|s| s.parse::<i32>().ok()) == Some(sid)
                && start.is_some_and(|s| s >= min_start)
        })
        .collect()
}

#[cfg(target_os = "macos")]
pub fn session_members(sid: i32, min_start: u64) -> Vec<i32> {
    let mut pids = vec![0i32; 4096];
    loop {
        let size = std::mem::size_of_val(pids.as_slice());
        // SAFETY: libproc receives a writable buffer of exactly size bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size as i32) };
        if count <= 0 {
            return Vec::new();
        }
        if (count as usize) < pids.len() {
            pids.truncate(count as usize);
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }
    pids.retain(|&pid| {
        // SAFETY: getsid only queries process metadata.
        pid > 1
            && unsafe { libc::getsid(pid) } == sid
            && process_info(pid).is_some_and(|info| {
                info.pbi_status != libc::SZOMB
                    && info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec >= min_start
            })
    });
    pids
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn session_members(sid: i32, _min_start: u64) -> Vec<i32> {
    let Ok(out) = std::process::Command::new("pgrep")
        .args(["-s", &sid.to_string()])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .filter(|pid| is_alive(*pid))
        .collect()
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
    fn desktop_reopens_the_live_port_without_changing_process_identity() {
        let p = scratch().join("native.pid");
        let pid = std::process::id() as i32;
        write(&p, pid).unwrap();
        assert_eq!(app_port(&p).unwrap(), None);
        write_app(&p, pid, 9191).unwrap();
        assert_eq!(running_pid(&p), Some(pid));
        assert_eq!(app_port(&p).unwrap(), Some(9191));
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
