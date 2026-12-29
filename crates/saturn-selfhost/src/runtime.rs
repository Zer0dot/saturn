//! The microVM backend seam: one tenant OCI image booted through libkrun on
//! KVM (Linux) or Hypervisor.framework (Apple Silicon). [`host_runtime`]
//! builds the platform's runtime.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyhow::Result;

/// A host directory shared via virtio-fs, separate from the `/data` disk.
/// In rootless mode, guest agents need an idmapped share to write.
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
/// `/data` is one: the guest kernel enforces agent-vs-root ownership inside it.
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

/// Host-side passt userspace-network backend for one boot (Linux). The boot
/// path spawns it; it outlives `up`, so `down`/`nuke` stop it via `pid_file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasstSpec {
    /// Resolved passt binary (bundled in the AppDir, else on PATH).
    pub bin: PathBuf,
    /// Control-socket path libkrun connects to.
    pub sock: PathBuf,
    pub pid_file: PathBuf,
    /// Never the guest console log, which libkrun truncates at VM start.
    pub log_file: PathBuf,
}

/// Host-side gvproxy userspace-network backend for one boot (macOS), with the
/// same lifecycle as passt.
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
    /// Control API token file; exists only while gvproxy starts.
    pub token_file: PathBuf,
    pub pid_file: PathBuf,
    /// Never the guest console log, which libkrun truncates at VM start.
    pub log_file: PathBuf,
}

/// The per-platform userspace network backend behind the guest's net device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetSpec {
    Passt(PasstSpec),
    Gvproxy(GvproxySpec),
}

/// How the `0600` boot env file reaches the guest, off the world-readable
/// kernel cmdline: a virtio-fs share on Linux, a virtio-block image on macOS
/// (Hypervisor.framework attaches only the root virtio-fs tag).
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

/// Everything libkrun needs to boot one guest.
// Most fields are read only by the `libkrun` boot path.
#[allow(dead_code)]
#[derive(Clone)]
pub struct VmSpec {
    /// Unpacked OCI image rootfs the guest boots from.
    pub rootfs: PathBuf,
    pub cpus: u32,
    pub mem_mib: u32,
    /// Host->guest TCP forwards, realized by the net backend.
    pub port_maps: Vec<PortMap>,
    pub net: NetSpec,
    /// Host→guest virtio-fs shares (optional local-workspace mounts).
    pub mounts: Vec<Mount>,
    /// Guest-owned block devices (the `/data` ext4 image).
    pub disks: Vec<Disk>,
    /// A [`BootEnv::Block`] is added after [`Self::disks`], so its guest
    /// device node is `/dev/vd` + `disks.len()`.
    pub boot_env: BootEnv,
    /// Guest environment, secrets included: staged on [`Self::boot_env`] and
    /// sourced by the guest, never passed as envp (which rides the cmdline).
    pub env: Vec<(String, String)>,
    /// Guest entrypoint argv: one `/bin/sh -c "…"` line, since libkrun
    /// rejects multi-line argv.
    pub entrypoint: Vec<String>,
}

/// A microVM hypervisor backend. Single-instance per host, so lifecycle is keyed
/// on the runtime's own pidfile rather than a name argument.
pub trait Runtime {
    /// Boot `spec`: fork the VM child, record its PID, and return.
    fn boot(&self, spec: &VmSpec) -> Result<()>;

    /// Stop the guest if running. Idempotent.
    fn shutdown(&self) -> Result<()>;

    fn is_running(&self) -> bool;
}

/// libkrun on KVM (Linux) or Hypervisor.framework (Apple Silicon) with a
/// pidfile-backed lifecycle. `boot` needs the `libkrun` feature, so the default
/// build links no libkrun.
pub struct HostRuntime {
    pid_file: PathBuf,
    /// Guest console log destination.
    #[cfg_attr(not(feature = "libkrun"), allow(dead_code))]
    log_file: PathBuf,
    /// passt (Linux) or gvproxy (macOS).
    net_pid_file: PathBuf,
}

/// The single construction site selecting the platform runtime.
pub fn host_runtime(cfg: &crate::config::Config) -> HostRuntime {
    #[cfg(target_os = "linux")]
    let net_pid_file = cfg.passt_pid_file();
    #[cfg(target_os = "macos")]
    let net_pid_file = cfg.gvproxy_pid_file();
    HostRuntime {
        pid_file: cfg.pid_file(),
        log_file: cfg.log_file(),
        net_pid_file,
    }
}

impl Runtime for HostRuntime {
    #[cfg(not(feature = "libkrun"))]
    fn boot(&self, _spec: &VmSpec) -> Result<()> {
        let lib = if cfg!(target_os = "macos") {
            "libkrun.dylib"
        } else {
            "libkrun.so"
        };
        anyhow::bail!(
            "this build has no libkrun backend — install the packaged release \
             (https://github.com/Zer0dot/saturn-selfhost) or rebuild with \
             `--features libkrun` with {lib} and its headers available"
        )
    }

    #[cfg(feature = "libkrun")]
    fn boot(&self, spec: &VmSpec) -> Result<()> {
        crate::libkrun::boot(spec, &self.pid_file, &self.log_file)
    }

    fn shutdown(&self) -> Result<()> {
        // running_pid checks the recorded start time: never a reused PID. The
        // net backend outlives `up`; unstopped it leaks its listener/sockets.
        for pid_file in [&self.pid_file, &self.net_pid_file] {
            if let Some(pid) = crate::proc::running_pid(pid_file) {
                crate::proc::terminate(pid)?;
            }
            crate::proc::clear(pid_file);
        }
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
        let rt = HostRuntime {
            pid_file: PathBuf::from("/nonexistent/pid"),
            log_file: PathBuf::from("/dev/null"),
            net_pid_file: PathBuf::from("/nonexistent/passt.pid"),
        };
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
        assert!(err.to_string().contains("packaged release"));
        assert!(err.to_string().contains("libkrun.so"));
    }

    #[test]
    fn linux_host_runtime_tracks_the_vm_and_passt_pidfiles() {
        let p = std::path::Path::new("/nonexistent");
        let cfg = crate::config::Config::resolve(p, p, p, Some(p), |_| None).unwrap();
        let rt = host_runtime(&cfg);
        assert_eq!(rt.pid_file, cfg.pid_file());
        assert_eq!(rt.net_pid_file, cfg.passt_pid_file());
    }

    #[test]
    fn shutdown_clears_the_passt_pidfile() {
        // A stale pidfile would make a later `down` signal a recycled PID.
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("selfhost-rt-test-{}", hex::encode(s)));
        std::fs::create_dir_all(&dir).unwrap();
        let vm_pid = dir.join("vm.pid");
        let passt_pid = dir.join("passt.pid");
        std::fs::write(&vm_pid, "2000000000 0").unwrap();
        std::fs::write(&passt_pid, "2000000000 0").unwrap();
        let rt = HostRuntime {
            pid_file: vm_pid.clone(),
            log_file: PathBuf::from("/dev/null"),
            net_pid_file: passt_pid.clone(),
        };
        rt.shutdown().unwrap();
        assert!(!vm_pid.exists(), "vm pidfile must be cleared");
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
            token_file: PathBuf::from("/t"),
            pid_file: PathBuf::from("/p"),
            log_file: PathBuf::from("/l"),
        });
        assert_eq!(gv.backend().guest_addr, "192.168.127.2");
    }
}
