//! Agent jobs start their own process groups. Give each child runtime its
//! own session so a restart or retirement can drain just its jobs.

use super::*;
use crate::{fsutil, proc};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;

const DIR: &str = "canvas-sessions";

fn read(path: &Path) -> Option<(i32, u64)> {
    let data = fs::read(path).ok()?;
    let sid = i32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
    if sid <= 1 {
        return None;
    }
    let start = data
        .get(4..12)
        .map(|bytes| u64::from_ne_bytes(bytes.try_into().unwrap()))
        .unwrap_or(0);
    if start != 0 && proc::start_time(sid).is_some_and(|actual| actual != start) {
        return None;
    }
    Some((sid, start))
}

pub(super) fn orphans(cfg: &Config, stop: bool) -> Result<Vec<i32>> {
    let dir = cfg.run_dir.join(DIR);
    if !fsutil::check_owner_dir(&dir)? {
        return Ok(vec![]);
    }
    let mut orphans = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if let Some((sid, start)) = read(&path) {
            let members = proc::session_members(sid, start);
            if stop && !members.is_empty() {
                proc::terminate_session(sid, start)?;
            }
            orphans.extend(members);
        }
        if stop {
            proc::clear(&path);
        }
    }
    Ok(orphans)
}

pub(super) fn launch(mut cmd: Command, run_dir: &Path, id: &str) -> Result<(Child, PathBuf)> {
    let dir = run_dir.join(DIR);
    fsutil::ensure_owner_dir(&dir)?;
    let path = dir.join(id);
    if let Some((sid, start)) = read(&path) {
        anyhow::ensure!(
            proc::session_members(sid, start).is_empty(),
            "previous canvas session is still live"
        );
    }
    let mut record = fsutil::create_private_file(&path)?;
    let fd = record.as_raw_fd();
    // SAFETY: only async-signal-safe syscalls; fd stays open through spawn.
    // Record the PID before leaving the stack session, even on supervisor loss.
    unsafe {
        cmd.pre_exec(move || {
            let pid = libc::getpid().to_ne_bytes();
            if libc::write(fd, pid.as_ptr().cast(), pid.len()) != pid.len() as isize
                || libc::setsid() < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    if let Some(start) = proc::start_time(child.id() as i32) {
        if let Err(error) = record.write_all(&start.to_ne_bytes()) {
            eprintln!("[native] cannot record canvas start time: {error}");
        }
    }
    Ok((child, path))
}

pub(super) fn drain(child: &Child, path: &Path) {
    // The unreaped leader pins this session number even after a crash.
    let sid = child.id() as i32;
    match proc::terminate_session(sid, 0) {
        Ok(()) => proc::clear(path),
        Err(error) => eprintln!("[native] cannot drain canvas {sid}: {error}"),
    }
}
