//! Pidfile-based lifecycle for the microVM, its net backend and native
//! sessions. libkrun renames the process mid-boot, so comm-matching would be
//! ambiguous; a recorded start-time guards against PID reuse.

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

#[cfg(target_os = "linux")]
struct Stat {
    dead: bool,
    sid: Option<i32>,
    /// Clock ticks since boot.
    start: Option<u64>,
}

/// `/proc/<pid>/stat`, split after the last `)` since `comm` may hold spaces
/// and parens: index 0 is state (field 3), 3 the session, 19 starttime (22).
#[cfg(target_os = "linux")]
fn stat(pid: i32) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(target_os = "linux")]
fn parse_stat(raw: &str) -> Option<Stat> {
    let fields: Vec<&str> = raw.rsplit_once(')')?.1.split_whitespace().collect();
    Some(Stat {
        dead: matches!(*fields.first()?, "Z" | "X"),
        sid: fields.get(3).and_then(|s| s.parse().ok()),
        start: fields.get(19).and_then(|s| s.parse().ok()),
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn start_time(pid: i32) -> Option<u64> {
    stat(pid)?.start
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
    if stat(pid).is_some_and(|s| s.dead) && thread_count(pid) <= 1 {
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
    let gone = || !is_alive(pid);
    signal(pid, libc::SIGTERM);
    if poll_until(Duration::from_secs(5), gone) {
        return Ok(());
    }
    // Didn't honor SIGTERM — force it and give the port a moment to release.
    signal(pid, libc::SIGKILL);
    anyhow::ensure!(
        poll_until(Duration::from_secs(3), gone),
        "process {pid} did not stop after SIGKILL"
    );
    Ok(())
}

/// Stop everything in session `sid` started no earlier than `min_start` (the
/// recorded leader start-time), leader alive or not: SIGTERM, then SIGKILL.
pub fn terminate_session(sid: i32, min_start: u64) -> Result<()> {
    anyhow::ensure!(sid > 1, "refusing to signal session {sid}");
    let gone = || session_members(sid, min_start).is_empty();
    signal_session(sid, min_start, libc::SIGTERM);
    if poll_until(Duration::from_secs(10), gone) {
        return Ok(());
    }
    signal_session(sid, min_start, libc::SIGKILL);
    anyhow::ensure!(
        poll_until(Duration::from_secs(3), gone),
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

/// Poll `done` every 50ms until it holds or `timeout` elapses.
fn poll_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if done() {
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
        .filter(|&pid| {
            stat(pid).is_some_and(|s| {
                !s.dead && s.sid == Some(sid) && s.start.is_some_and(|t| t >= min_start)
            })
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

/// Send `sig`, treating "already gone" as success.
fn signal(pid: i32, sig: i32) {
    // SAFETY: signalling a pid we recorded; no memory effects.
    unsafe { libc::kill(pid, sig) };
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

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_stat_reads_state_session_and_start_after_the_last_paren() {
        let tail = "1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 0";
        let cases = [
            (
                format!("12 (a) (b c) S {tail}"),
                Some((false, Some(7), Some(4242))),
            ),
            (
                format!("12 (sh) Z {tail}"),
                Some((true, Some(7), Some(4242))),
            ),
            (
                format!("12 (sh) X {tail}"),
                Some((true, Some(7), Some(4242))),
            ),
            ("12 (sh) S 1 7".to_string(), Some((false, None, None))),
            ("12 (sh)".to_string(), None),
            ("garbage".to_string(), None),
        ];
        for (raw, want) in cases {
            let got = parse_stat(&raw).map(|s| (s.dead, s.sid, s.start));
            assert_eq!(got, want, "{raw}");
        }
    }

    #[test]
    fn running_pid_requires_a_live_process_with_the_recorded_start() {
        let p = scratch().join("vm.pid");
        let me = std::process::id() as i32;
        write(&p, me).unwrap();
        assert_eq!(read_entry(&p).map(|(pid, _)| pid), Some(me));
        assert_eq!(running_pid(&p), Some(me));
        // A wrong start-time means a recycled PID: never reported or signalled.
        for stale in [format!("{me} 1"), "2000000000 0".into()] {
            fs::write(&p, &stale).unwrap();
            assert_eq!(running_pid(&p), None, "{stale}");
        }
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
