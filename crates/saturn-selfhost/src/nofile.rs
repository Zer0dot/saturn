//! Raise the `RLIMIT_NOFILE` soft limit before booting the VM.
//!
//! The VM is a fork of this process and holds a host fd for every open guest
//! file (virtiofs) plus the net backend's sockets — far more than the default
//! soft limits allow (256 on macOS, 1024 on many Linux distros). Baking the
//! raise into the launcher means a fresh terminal can never regress it; the
//! forked VM child and spawned net-backend subprocess inherit the limit.

/// Soft-limit target, clamped to the hard limit and the platform cap.
const TARGET: libc::rlim_t = 100_000;

/// Best-effort raise of the soft limit toward [`TARGET`]. Never lowers an
/// already-higher limit; warns on failure instead of erroring, so a boot that
/// would die later with EMFILE at least names the cause up front.
pub fn raise() {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes into a local we own; no other effects.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
        return;
    }
    let Some(want) = wanted(rl.rlim_cur, rl.rlim_max, platform_cap()) else {
        return;
    };
    let raised = libc::rlimit {
        rlim_cur: want,
        rlim_max: rl.rlim_max,
    };
    // SAFETY: raising our own process's soft limit; no memory effects.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
        eprintln!(
            "warning: couldn't raise the open-file limit past {} ({}); \
             the VM may run out of file descriptors",
            rl.rlim_cur,
            std::io::Error::last_os_error()
        );
    }
}

/// The soft limit to request: `None` when the current one already meets the
/// achievable target (nothing to do, and never lower an existing limit).
fn wanted(cur: libc::rlim_t, max: libc::rlim_t, cap: libc::rlim_t) -> Option<libc::rlim_t> {
    let target = TARGET.min(max).min(cap);
    (cur < target).then_some(target)
}

/// macOS rejects soft limits above `kern.maxfilesperproc` with EINVAL even
/// when the hard limit reads as unlimited; fall back to OPEN_MAX (10240) if
/// the sysctl probe fails.
#[cfg(target_os = "macos")]
fn platform_cap() -> libc::rlim_t {
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: sysctlbyname writes at most `len` bytes into the int we own;
    // the name is NUL-terminated.
    let rc = unsafe {
        libc::sysctlbyname(
            b"kern.maxfilesperproc\0".as_ptr().cast(),
            (&mut v as *mut i32).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && v > 0 {
        v as libc::rlim_t
    } else {
        10240
    }
}

#[cfg(not(target_os = "macos"))]
fn platform_cap() -> libc::rlim_t {
    libc::RLIM_INFINITY
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_raises_to_the_smallest_bound() {
        // macOS shape: tiny soft, unlimited hard, sysctl-capped.
        assert_eq!(wanted(256, libc::RLIM_INFINITY, 61440), Some(61440));
        // Hard limit below target wins.
        assert_eq!(wanted(256, 10240, libc::RLIM_INFINITY), Some(10240));
        // Nothing constrains: the target itself.
        assert_eq!(
            wanted(1024, libc::RLIM_INFINITY, libc::RLIM_INFINITY),
            Some(TARGET)
        );
    }

    #[test]
    fn wanted_never_lowers_or_rerequests() {
        assert_eq!(
            wanted(TARGET, libc::RLIM_INFINITY, libc::RLIM_INFINITY),
            None
        );
        assert_eq!(
            wanted(TARGET * 2, libc::RLIM_INFINITY, libc::RLIM_INFINITY),
            None
        );
        assert_eq!(wanted(61440, libc::RLIM_INFINITY, 61440), None);
    }

    #[test]
    fn raise_lifts_this_process_to_the_achievable_target() {
        raise();
        let mut rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) }, 0);
        let achievable = TARGET.min(rl.rlim_max).min(platform_cap());
        assert!(
            rl.rlim_cur >= achievable,
            "soft limit {} below achievable {achievable}",
            rl.rlim_cur
        );
    }
}
