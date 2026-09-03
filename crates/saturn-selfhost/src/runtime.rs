//! The microVM backend seam.
//!
//! Every platform runs the *same* tenant OCI image; only the hypervisor differs
//! — KVM on Linux, Hypervisor.framework on Apple Silicon. Both are reached
//! through libkrun, but they are wired as separate `Runtime` impls so the
//! platform split lives behind one trait instead of leaking into the commands.
//! [`host_runtime`] is the single construction site selecting the platform impl.

use std::net::Ipv4Addr;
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

/// One host->guest TCP forward. `bind.is_unspecified()` (`0.0.0.0`) means
/// every host interface; a concrete address scopes the forward to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMap {
    pub bind: Ipv4Addr,
    pub host: u16,
    pub guest: u16,
}

/// Host-side passt userspace-network backend for one boot (Linux).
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
    /// passt's own stdout+stderr log — never the guest console log, which
    /// libkrun truncates at VM start.
    pub log_file: PathBuf,
}

/// Host-side gvproxy userspace-network backend for one boot (macOS).
///
/// Same lifecycle model as passt: the boot path spawns gvproxy on the host,
/// records its PID for `down`/`nuke`, and libkrun's net device attaches to
/// `vfkit_sock` (unixgram). The host->guest port forward is exposed through the
/// HTTP API on `api_sock`; `config_file` carries the host-access-suppressing
/// stack config gvproxy has no CLI flags for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvproxySpec {
    /// Resolved gvproxy binary (bundled next to the launcher, else on PATH).
    pub bin: PathBuf,
    /// unixgram socket libkrun's vfkit-mode net device sends frames to.
    pub vfkit_sock: PathBuf,
    /// Control API socket the port forward is exposed through.
    pub api_sock: PathBuf,
    /// Generated YAML config disabling gvproxy's guest->host conveniences.
    pub config_file: PathBuf,
    /// Where we record gvproxy's PID for lifecycle commands.
    pub pid_file: PathBuf,
    /// gvproxy's own stdout+stderr log — never the guest console log, which
    /// libkrun truncates at VM start.
    pub log_file: PathBuf,
}

/// The per-platform userspace network backend behind the guest's net device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetSpec {
    Passt(PasstSpec),
    Gvproxy(GvproxySpec),
}

/// How the `0600` boot env file reaches the guest — sourced then discarded by the
/// init preamble before any Saturn process starts, so the secrets never touch the
/// world-readable guest kernel cmdline.
///
/// Linux uses a dedicated virtio-fs [`Share`](BootEnv::Share). Hypervisor.framework
/// only attaches the *root* virtio-fs tag — secondary shares come up tagless and
/// won't mount — so macOS delivers the env as a tiny virtio-[`Block`](BootEnv::Block)
/// image the guest mounts by device node instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootEnv {
    Share(Mount),
    Block(Disk),
}

impl NetSpec {
    /// The guest-link constants this backend pins.
    pub fn backend(&self) -> &'static crate::netcfg::Backend {
        match self {
            NetSpec::Passt(_) => &crate::netcfg::PASST,
            NetSpec::Gvproxy(_) => &crate::netcfg::GVPROXY,
        }
    }
}

/// Everything libkrun needs to boot one guest. Built by the `up` command from
/// the unpacked image rootfs, the resolved config, and the secret pair.
///
// Most fields are read only by the `libkrun` boot path; the default build's
// `boot` is a `bail!` stub, so they'd trip dead_code there.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct VmSpec {
    /// Unpacked OCI image rootfs the guest boots from (`krun_set_root`).
    pub rootfs: PathBuf,
    pub cpus: u32,
    pub mem_mib: u32,
    /// Host->guest TCP forwards — guest `:8080` (Caddy) reachable on the host,
    /// plus the Codex OAuth callback port when it could be reserved. Realized
    /// by the net backend (passt `-t` / gvproxy's expose API), because
    /// `krun_set_port_map` returns `-ENOTSUP` once a net device is added.
    pub port_maps: Vec<PortMap>,
    /// Host-side userspace network backend. A real net device gives the guest its
    /// own netns (so `127.0.0.1` stays guest-internal — no TSI host-loopback
    /// leak); the backend libkrun attaches to differs per platform.
    pub net: NetSpec,
    /// Host→guest virtio-fs shares (optional local-workspace mounts).
    pub mounts: Vec<Mount>,
    /// Guest-owned block devices (the `/data` ext4 image).
    pub disks: Vec<Disk>,
    /// How the `0600` boot env file is carried into the guest — a virtio-fs share
    /// (Linux) or a virtio-block image (macOS). Sourced then discarded by the init
    /// preamble before any Saturn process starts, so the secrets never reach the
    /// world-readable guest cmdline. A [`BootEnv::Block`] is added to libkrun after
    /// [`Self::disks`], so its guest device node is `/dev/vd` + `disks.len()`.
    pub boot_env: BootEnv,
    /// Guest environment (`ROLE`, the two secrets, the `/data/state` DB paths …),
    /// staged into an `export KEY=value` file on [`Self::boot_env`] and sourced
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

/// The platform's hypervisor backend: KVM on Linux, Hypervisor.framework on
/// Apple Silicon.
#[cfg(target_os = "linux")]
pub type HostRuntime = KvmRuntime;
#[cfg(target_os = "macos")]
pub type HostRuntime = HvfRuntime;

/// The single construction site selecting the platform runtime.
pub fn host_runtime(cfg: &crate::config::Config) -> HostRuntime {
    #[cfg(target_os = "linux")]
    {
        KvmRuntime::new(cfg.pid_file(), cfg.log_file(), cfg.passt_pid_file())
    }
    #[cfg(target_os = "macos")]
    {
        HvfRuntime::new(cfg.pid_file(), cfg.log_file(), cfg.gvproxy_pid_file())
    }
}

/// Linux / KVM backend. Lifecycle (is_running / shutdown) is real and
/// pidfile-backed; `boot` links `krun-sys` and is gated behind the `libkrun`
/// feature so the default build needs no `libkrun.so`.
#[cfg(target_os = "linux")]
pub struct KvmRuntime {
    pid_file: PathBuf,
    /// Guest console log destination (consumed by the libkrun boot path).
    #[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
    log_file: PathBuf,
    /// passt's pidfile — stopped alongside the VM so no orphaned backend lingers.
    passt_pid_file: PathBuf,
}

#[cfg(target_os = "linux")]
impl KvmRuntime {
    pub fn new(pid_file: PathBuf, log_file: PathBuf, passt_pid_file: PathBuf) -> Self {
        Self {
            pid_file,
            log_file,
            passt_pid_file,
        }
    }
}

#[cfg(target_os = "linux")]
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

/// macOS / Hypervisor.framework backend (Apple Silicon). Same pidfile-backed
/// lifecycle as [`KvmRuntime`], with gvproxy as the network backend to reap.
#[cfg(target_os = "macos")]
pub struct HvfRuntime {
    pid_file: PathBuf,
    /// Guest console log destination (consumed by the libkrun boot path).
    #[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
    log_file: PathBuf,
    /// gvproxy's pidfile — stopped alongside the VM so no orphaned backend lingers.
    gvproxy_pid_file: PathBuf,
}

#[cfg(target_os = "macos")]
impl HvfRuntime {
    pub fn new(pid_file: PathBuf, log_file: PathBuf, gvproxy_pid_file: PathBuf) -> Self {
        Self {
            pid_file,
            log_file,
            gvproxy_pid_file,
        }
    }
}

#[cfg(target_os = "macos")]
impl Runtime for HvfRuntime {
    #[cfg(not(feature = "libkrun"))]
    fn boot(&self, _spec: &VmSpec) -> Result<()> {
        anyhow::bail!(
            "this build has no libkrun backend — install the packaged release \
             (https://github.com/Zer0dot/saturn-selfhost) or rebuild with \
             `--features libkrun` with libkrun.dylib and its headers available"
        )
    }

    #[cfg(feature = "libkrun")]
    fn boot(&self, spec: &VmSpec) -> Result<()> {
        crate::libkrun::boot(spec, &self.pid_file, &self.log_file)
    }

    fn shutdown(&self) -> Result<()> {
        if let Some(pid) = crate::proc::running_pid(&self.pid_file) {
            crate::proc::terminate(pid)?;
        }
        crate::proc::clear(&self.pid_file);
        // Stop the host-side gvproxy backend too; it outlives `up` (orphaned to
        // init) so it must be killed explicitly or it leaks its sockets.
        if let Some(pid) = crate::proc::running_pid(&self.gvproxy_pid_file) {
            crate::proc::terminate(pid)?;
        }
        crate::proc::clear(&self.gvproxy_pid_file);
        Ok(())
    }

    fn is_running(&self) -> bool {
        crate::proc::running_pid(&self.pid_file).is_some()
    }
}

#[cfg(all(test, not(feature = "libkrun"), target_os = "linux"))]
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
                rootfs: PathBuf::new(),
                cpus: 1,
                mem_mib: 1,
                port_maps: vec![PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 1,
                    guest: 1,
                }],
                net: NetSpec::Passt(PasstSpec {
                    bin: PathBuf::from("passt"),
                    sock: PathBuf::from("/run/passt.sock"),
                    pid_file: PathBuf::from("/run/passt.pid"),
                    log_file: PathBuf::from("/dev/null"),
                }),
                mounts: vec![],
                disks: vec![],
                boot_env: BootEnv::Share(Mount {
                    host: PathBuf::from("/run/boot"),
                    guest: PathBuf::from("/run/saturn-boot"),
                    writable: false,
                }),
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

    #[test]
    fn net_spec_maps_to_its_backend_constants() {
        let passt = NetSpec::Passt(PasstSpec {
            bin: PathBuf::from("passt"),
            sock: PathBuf::from("/s"),
            pid_file: PathBuf::from("/p"),
            log_file: PathBuf::from("/l"),
        });
        assert_eq!(passt.backend().guest_addr, "172.16.0.2");
        let gv = NetSpec::Gvproxy(GvproxySpec {
            bin: PathBuf::from("gvproxy"),
            vfkit_sock: PathBuf::from("/n"),
            api_sock: PathBuf::from("/a"),
            config_file: PathBuf::from("/c"),
            pid_file: PathBuf::from("/p"),
            log_file: PathBuf::from("/l"),
        });
        assert_eq!(gv.backend().guest_addr, "192.168.127.2");
    }
}
