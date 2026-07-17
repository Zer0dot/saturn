//! The microVM backend seam.
//!
//! Every platform runs the *same* tenant OCI image; only the hypervisor differs
//! — KVM on Linux, Hypervisor.framework on Apple Silicon. Both are reached
//! through libkrun, but they are wired as separate `Runtime` impls so the
//! platform split lives behind one trait instead of leaking into the commands.
//! Today only [`KvmRuntime`] exists (Linux); the Mac impl slots in later without
//! touching callers.

use std::path::PathBuf;

use anyhow::Result;

/// A host directory exposed inside the guest via virtio-fs.
///
/// Used for opt-in local-workspace mounts (point Saturn at a real project dir so
/// agents work on actual files). NOT used for `/data`: virtiofs performs host
/// file ops as the raw guest uid, so a non-root guest user writing through it
/// fails rootless. `/data` is a [`Disk`] instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Host directory to share.
    pub host: PathBuf,
    /// Absolute guest path it appears at.
    pub guest: PathBuf,
    /// Whether the guest may write through it.
    pub writable: bool,
}

/// A host filesystem image exposed to the guest as a virtio-block device.
///
/// `/data` uses this: the guest mounts a real ext4 filesystem it owns, so its
/// `agent` (1001) vs root (0) ownership is enforced by the guest kernel inside
/// the image with zero host credential-switching — keeping the agent's
/// protection while needing only a single-uid host map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// libkrun block identifier.
    pub id: String,
    /// Host path to the filesystem image.
    pub image: PathBuf,
    /// Absolute guest mount point.
    pub guest: PathBuf,
    pub read_only: bool,
}

/// Host-side passt userspace-network backend for one boot.
///
/// libkrun spawns nothing itself: the boot path spawns passt on the host, then
/// hands libkrun a pre-connected fd to `sock`. `pid_file` records passt's PID so
/// `down`/`nuke` can stop it (it is orphaned to init when `up` exits, not a
/// reapable child).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasstSpec {
    /// Resolved passt binary (bundled in the AppDir, else on PATH).
    pub bin: PathBuf,
    /// Control-socket path libkrun connects to.
    pub sock: PathBuf,
    /// Where passt writes/where we record its PID for lifecycle commands.
    pub pid_file: PathBuf,
    /// Guest console log for passt's own stderr.
    pub log_file: PathBuf,
}

/// Everything libkrun needs to boot one guest. Built by the `up` command from
/// the unpacked image rootfs, the resolved config, and the secret pair.
///
// Fields are consumed by the libkrun boot impl (the follow-on increment); the
// current `boot` stub ignores the spec, so the non-test binary reads none of
// them yet. The contract is exercised by the commands tests.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct VmSpec {
    /// Single-instance VM name on the host.
    pub name: String,
    /// Unpacked OCI image rootfs the guest boots from (`krun_set_root`).
    pub rootfs: PathBuf,
    pub cpus: u32,
    pub mem_mib: u32,
    /// `(host, guest)` TCP forward — guest `:8080` (Caddy) reachable on the host.
    /// Realized as a passt `-t` forward (a net device disables TSI, and
    /// `krun_set_port_map` returns `-ENOTSUP` once passt is the backend).
    pub port_map: (u16, u16),
    /// Host-side passt backend wiring. A real net device gives the guest its own
    /// netns (so `127.0.0.1` stays guest-internal — no TSI host-loopback leak);
    /// passt is the userspace backend libkrun connects to over `sock`.
    pub passt: PasstSpec,
    /// Host→guest virtio-fs shares (optional local-workspace mounts).
    pub mounts: Vec<Mount>,
    /// Guest-owned block devices (the `/data` ext4 image).
    pub disks: Vec<Disk>,
    /// Dedicated virtio-fs share carrying the `0600` boot env file. Its guest dir
    /// is sourced then unmounted by the init preamble before any Saturn process
    /// starts, so the secrets never reach the world-readable guest cmdline.
    pub boot_share: Mount,
    /// Guest environment (`ROLE`, the two secrets, the `/data/state` DB paths …),
    /// staged into an `export KEY=value` file on [`Self::boot_share`] and sourced
    /// by the guest — never handed to `krun_set_exec`, whose envp libkrun leaks
    /// onto the world-readable guest kernel cmdline.
    pub env: Vec<(String, String)>,
    /// Guest entrypoint argv. Kept to a single `/bin/sh -c "…"` string because
    /// libkrun rejects multi-line argv (InvalidAscii); the shell seeds
    /// `/etc/hosts` localhost before exec-ing the image entrypoint.
    pub entrypoint: Vec<String>,
}

/// A microVM hypervisor backend. Single-instance per host, so lifecycle is keyed
/// on the runtime's own pidfile rather than a name argument.
pub trait Runtime {
    /// Boot `spec` to a running guest. The real impl forks a child that calls
    /// `krun_start_enter` (which *becomes* the VM and never returns), records the
    /// child PID, then returns control to the parent once the guest is launched.
    fn boot(&self, spec: &VmSpec) -> Result<()>;

    /// Stop the guest if running. Idempotent.
    fn shutdown(&self) -> Result<()>;

    /// Whether the guest is currently running.
    fn is_running(&self) -> bool;
}

/// Linux / KVM backend. Lifecycle (is_running / shutdown) is real and
/// pidfile-backed; `boot` links `krun-sys` and is gated behind the `libkrun`
/// feature so the default build needs no `libkrun.so`.
pub struct KvmRuntime {
    pid_file: PathBuf,
    /// Guest console log destination (consumed by the libkrun boot path).
    #[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
    log_file: PathBuf,
    /// passt's pidfile — stopped alongside the VM so no orphaned backend lingers.
    passt_pid_file: PathBuf,
}

impl KvmRuntime {
    pub fn new(pid_file: PathBuf, log_file: PathBuf, passt_pid_file: PathBuf) -> Self {
        Self {
            pid_file,
            log_file,
            passt_pid_file,
        }
    }
}

impl Runtime for KvmRuntime {
    #[cfg(not(feature = "libkrun"))]
    fn boot(&self, _spec: &VmSpec) -> Result<()> {
        anyhow::bail!(
            "this build has no libkrun backend — install the packaged release \
             (https://github.com/Zer0dot/saturn-selfhost) or rebuild with \
             `--features libkrun` with libkrun.so and its headers available"
        )
    }

    #[cfg(feature = "libkrun")]
    fn boot(&self, spec: &VmSpec) -> Result<()> {
        crate::libkrun::boot(spec, &self.pid_file, &self.log_file)
    }

    fn shutdown(&self) -> Result<()> {
        // Only signal a PID confirmed to still be *our* VM (running_pid checks the
        // recorded start-time), never a process that reused the number.
        if let Some(pid) = crate::proc::running_pid(&self.pid_file) {
            crate::proc::terminate(pid)?;
        }
        crate::proc::clear(&self.pid_file);
        // Stop the host-side passt backend too; it outlives `up` (orphaned to
        // init) so it must be killed explicitly or it leaks a listener + fd.
        if let Some(pid) = crate::proc::running_pid(&self.passt_pid_file) {
            crate::proc::terminate(pid)?;
        }
        crate::proc::clear(&self.passt_pid_file);
        Ok(())
    }

    fn is_running(&self) -> bool {
        crate::proc::running_pid(&self.pid_file).is_some()
    }
}

#[cfg(all(test, not(feature = "libkrun")))]
mod tests {
    use super::*;

    #[test]
    fn featureless_boot_error_points_at_the_packaged_release() {
        let rt = KvmRuntime::new(
            PathBuf::from("/nonexistent/pid"),
            PathBuf::from("/dev/null"),
            PathBuf::from("/nonexistent/passt.pid"),
        );
        let err = rt
            .boot(&VmSpec {
                name: "t".into(),
                rootfs: PathBuf::new(),
                cpus: 1,
                mem_mib: 1,
                port_map: (1, 1),
                passt: PasstSpec {
                    bin: PathBuf::from("passt"),
                    sock: PathBuf::from("/run/passt.sock"),
                    pid_file: PathBuf::from("/run/passt.pid"),
                    log_file: PathBuf::from("/dev/null"),
                },
                mounts: vec![],
                disks: vec![],
                boot_share: Mount {
                    host: PathBuf::from("/run/boot"),
                    guest: PathBuf::from("/run/saturn-boot"),
                    writable: false,
                },
                env: vec![],
                entrypoint: vec![],
            })
            .unwrap_err();
        // The no-backend message is user-facing install guidance; keep it
        // pointing at the packaged release, not a dev-only build environment.
        assert!(err.to_string().contains("packaged release"));
    }

    #[test]
    fn shutdown_clears_the_passt_pidfile() {
        // shutdown must not leave the passt pidfile behind (a stale one would make
        // a later `down` try to signal a recycled PID). No live passt needed: a
        // dead recorded PID clears cleanly.
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("selfhost-rt-test-{}", hex::encode(s)));
        std::fs::create_dir_all(&dir).unwrap();
        let vm_pid = dir.join("vm.pid");
        let passt_pid = dir.join("passt.pid");
        std::fs::write(&passt_pid, "2000000000 0").unwrap();
        let rt = KvmRuntime::new(vm_pid, PathBuf::from("/dev/null"), passt_pid.clone());
        rt.shutdown().unwrap();
        assert!(!passt_pid.exists(), "passt pidfile must be cleared");
    }
}
