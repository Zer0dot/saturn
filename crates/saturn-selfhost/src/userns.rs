//! Privilege-free single-uid user namespace, so the guest runs as root.
//!
//! libkrun runs the guest workload as the host process's uid; rootless, that's
//! unprivileged, so the guest can't `mount`/`chown` and boot fails. We fix it the
//! same way `unshare -r` does: enter a new user namespace and map the guest's
//! root (uid 0) to our real host uid — a *single-entry* `uid_map`, which the
//! kernel lets an unprivileged process write with **no setuid helpers and no
//! `/etc/subuid`**.
//!
//! One uid is enough because `/data` (the only place the guest's non-root `agent`
//! user writes) is a guest-owned block device, not a host virtiofs share — see
//! the self-host-rootless-uid decision record. Done in-process before any thread
//! exists (`unshare(CLONE_NEWUSER)` requires single-threaded).

#[cfg(target_os = "linux")]
pub use imp::reenter;

/// No-op off Linux (no user namespaces / KVM there anyway).
#[cfg(not(target_os = "linux"))]
pub fn reenter() -> anyhow::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs;

    use anyhow::{Context, Result};

    /// Enter a user namespace with guest-root mapped to our host uid. Idempotent:
    /// if already namespaced root, does nothing.
    pub fn reenter() -> Result<()> {
        // Capture before unshare — afterwards getuid() reads the (still-unmapped)
        // overflow id until we install the map.
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };

        // SAFETY: unshare has no memory effects; CLONE_NEWUSER requires (and we
        // are) single-threaded here, called before any tokio runtime.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
            return Err(std::io::Error::last_os_error()).context(
                "creating a user namespace (enable unprivileged user namespaces: \
                 sysctl kernel.unprivileged_userns_clone=1 / user.max_user_namespaces>0)",
            );
        }

        // `setgroups=deny` is mandatory before writing gid_map unprivileged.
        // Absent on very old kernels — tolerate ENOENT.
        if let Err(e) = fs::write("/proc/self/setgroups", "deny") {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e).context("writing /proc/self/setgroups");
            }
        }
        // Single-entry maps: ns-id 0 → our real host id. No range, no helpers.
        fs::write("/proc/self/uid_map", format!("0 {uid} 1"))
            .context("writing /proc/self/uid_map")?;
        fs::write("/proc/self/gid_map", format!("0 {gid} 1"))
            .context("writing /proc/self/gid_map")?;
        Ok(())
    }
}
