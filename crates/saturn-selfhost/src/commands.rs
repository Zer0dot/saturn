//! Command handlers. Thin glue over [`crate::config`], [`crate::secrets`],
//! [`crate::image`], [`crate::health`], and [`crate::runtime`]: resolve config,
//! mint secrets, pull the image, boot, and poll for health. The actual
//! hypervisor boot lives behind the `libkrun` feature (default builds report
//! that they have no backend).

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::config::Config;
use crate::health;
use crate::runtime::{
    host_runtime, BootEnv, Disk, GvproxySpec, Mount, NetSpec, PasstSpec, PortMap, Runtime, VmSpec,
};
use crate::secrets::Secrets;

/// Guest port Caddy listens on inside the tenant image.
const GUEST_PORT: u16 = 8080;

/// Codex OAuth callback port. Fixed by OpenAI's client registration, so the
/// forward is host:1455 -> guest:1455 or the sign-in cannot work at all.
pub(crate) const CODEX_CALLBACK_PORT: u16 = 1455;

/// Assemble the full boot spec from config + secrets + the unpacked rootfs.
///
/// The env list and entrypoint are the contract with the tenant image. The env
/// never rides argv/envp (libkrun puts both on the world-readable guest kernel
/// cmdline): it is staged `0600` on [`VmSpec::boot_env`] and sourced by init.
pub(crate) fn build_vm_spec(cfg: &Config, secrets: &Secrets, rootfs: &Path) -> VmSpec {
    let mut cfg = cfg.clone();
    let port_busy = crate::health::port_in_use(Ipv4Addr::LOCALHOST, CODEX_CALLBACK_PORT)
        == crate::health::PortProbe::Busy;
    cfg.codex_oauth = cfg.codex_oauth && codex_survives_port_check(true, port_busy);
    build_vm_spec_for(&cfg, secrets, rootfs, std::env::consts::OS)
}

/// The forward is set up once, at boot, and passt exits if it can't bind: an
/// occupied port would take the whole VM down over an optional feature. Drop
/// the feature instead and say why.
pub(crate) fn codex_survives_port_check(enabled: bool, port_busy: bool) -> bool {
    if enabled && port_busy {
        eprintln!(
            "warning: port {CODEX_CALLBACK_PORT} is in use (a running `codex login`?) — \
             ChatGPT sign-in is off for this boot. Free it and restart to enable it."
        );
        return false;
    }
    enabled
}

/// App forward(s): loopback always, plus `cfg.bind` when it is any other
/// concrete address (`127.0.0.2` included — `is_loopback()` is too wide).
/// `bind` is not persisted, so every later bare command probes loopback;
/// keeping that forward regardless of `--bind` is what makes them correct.
/// Unspecified (`0.0.0.0`) already listens everywhere: a single entry.
fn app_port_maps(cfg: &Config) -> Vec<PortMap> {
    if cfg.bind.is_unspecified() {
        return vec![PortMap {
            bind: cfg.bind,
            host: cfg.port,
            guest: GUEST_PORT,
        }];
    }
    let loopback = PortMap {
        bind: Ipv4Addr::LOCALHOST,
        host: cfg.port,
        guest: GUEST_PORT,
    };
    if cfg.bind == Ipv4Addr::LOCALHOST {
        vec![loopback]
    } else {
        vec![
            loopback,
            PortMap {
                bind: cfg.bind,
                host: cfg.port,
                guest: GUEST_PORT,
            },
        ]
    }
}

/// The app forward(s), plus the Codex callback when the sign-in is enabled.
/// The callback ALWAYS binds loopback, same port on both sides: OpenAI
/// redirects the browser to `localhost:1455`, so the guest listener has to be
/// what answers there regardless of where the app itself is exposed.
fn codex_port_maps(cfg: &Config) -> Vec<PortMap> {
    let mut maps = app_port_maps(cfg);
    if codex_enabled(cfg) {
        maps.push(PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: CODEX_CALLBACK_PORT,
            guest: CODEX_CALLBACK_PORT,
        });
    }
    maps
}

/// Whether the guest may advertise the sign-in. Serving the app on 1455 takes
/// the callback port, and a duplicate host forward would refuse to start — so
/// the feature goes off rather than shipping a callback that hits Caddy.
fn codex_enabled(cfg: &Config) -> bool {
    cfg.codex_oauth && cfg.port != CODEX_CALLBACK_PORT
}

/// OS-explicit core of [`build_vm_spec`], so tests pin both platforms' specs
/// from any host.
pub(crate) fn build_vm_spec_for(
    cfg: &Config,
    secrets: &Secrets,
    rootfs: &Path,
    target_os: &str,
) -> VmSpec {
    // libkrun gives the guest workload no PATH; without it, exec falls back to
    // /bin:/usr/bin and misses runuser (Ubuntu ships it in /usr/sbin).
    let mut env: Vec<(String, String)> = vec![
        (
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        ),
        ("ROLE".into(), "tenant".into()),
        ("SATURN_SELFHOST__MANAGED_VM".into(), "true".into()),
    ];
    if std::env::var("SATURN_VERIFY_ISOLATION").as_deref() == Ok("1") {
        env.push(("SATURN_VERIFY_ISOLATION".into(), "1".into()));
    }
    for (k, v) in secrets.as_env() {
        env.push((k.to_string(), v.to_string()));
    }
    for (k, v) in [
        ("SATURN_DATABASE__PATH", "/data/state/saturn.db"),
        ("VIZ_DB_PATH", "/data/state/viz.db"),
        ("SATURN_UPLOADS__DIR", "/data/uploads"),
        // Skills must live on the volume: the rootfs is replaced on update.
        ("SATURN_SKILLS__DIR", "/data/skills"),
        ("SATURN_WORKSPACE__ROOT", "/data/workspace"),
        ("SATURN_TOOLS__BASH__WORKING_DIR", "/data/workspace"),
    ] {
        env.push((k.to_string(), v.to_string()));
    }
    // Tell agents about active host mounts; absent key => note vanishes next boot.
    if let Some(note) = mounts_note(&cfg.mounts) {
        env.push(("SATURN_WORKSPACE__MOUNTS_NOTE".into(), note));
    }
    // Durable runtime logs land on the persistent volume (root-only dir).
    env.push(("SATURN_LOGGING__DIR".into(), "/data/state/logs".into()));
    push_runtime_knobs(cfg, &mut env);

    let disks = vec![Disk {
        id: "data".into(),
        image: cfg.data_image(),
        guest: PathBuf::from("/data"),
        read_only: false,
    }];
    let mounts = cfg.mounts.clone();
    let boot_env = build_boot_env(cfg, target_os);

    let net = build_net_spec(cfg, target_os);
    let entrypoint = vec![
        "/bin/sh".into(),
        "-c".into(),
        guest_init_script(&disks, &boot_env, &mounts, net.backend()),
    ];
    VmSpec {
        rootfs: rootfs.to_path_buf(),
        cpus: cfg.cpus,
        mem_mib: cfg.mem_mib,
        port_maps: codex_port_maps(cfg),
        net,
        entrypoint,
        mounts,
        disks,
        boot_env,
        env,
    }
}

/// Operator knobs shared by the VM guest env and the native runtime env.
pub(crate) fn push_runtime_knobs(cfg: &Config, env: &mut Vec<(String, String)>) {
    // Operator verbosity control without an image rebuild.
    if let Some(rl) = &cfg.rust_log {
        env.push(("RUST_LOG".into(), rl.clone()));
    }
    // Same existing runtime public-URL configuration, never request/proxy
    // metadata. The read-only guest source has no host config-file fallback.
    if let Some(origin) = &cfg.external_base_url {
        env.push(("SATURN_API__EXTERNAL_BASE_URL".into(), origin.clone()));
    }
    // Agent cap: 0 disables enforcement entirely; unset keeps the image default.
    match cfg.cap {
        Some(0) => env.push(("SATURN_LIMITS__ENABLED".into(), "false".into())),
        Some(n) => env.push(("SATURN_LIMITS__MAX_PERSISTENT_AGENTS".into(), n.to_string())),
        None => {}
    }
    // Tool-loop bound per agent turn; unset keeps the image default.
    if let Some(n) = cfg.tool_rounds {
        env.push(("SATURN_TOOLS__MAX_TOOL_ROUNDS".into(), n.to_string()));
    }
    // Dispatcher cap; unset keeps the image default. Lands in the config
    // layer, so a cap saved via the app's settings still wins over it.
    if let Some(n) = cfg.max_concurrent {
        env.push(("SATURN_DISPATCHER__MAX_CONCURRENT".into(), n.to_string()));
    }
    // Self-host-only surface; without the paired port forward the callback
    // never lands, so the two are set together or not at all.
    if codex_enabled(cfg) {
        env.push(("SATURN_SELFHOST__CODEX_OAUTH".into(), "true".into()));
    }

}

/// The boot-env carrier: a virtio-fs share on Linux, a virtio-block image on
/// macOS (HVF attaches only the root virtio-fs tag, so a secondary share won't
/// mount). Both point the guest at [`crate::bootenv::GUEST_BOOT_DIR`].
fn build_boot_env(cfg: &Config, target_os: &str) -> BootEnv {
    let guest = PathBuf::from(crate::bootenv::GUEST_BOOT_DIR);
    if target_os == "macos" {
        BootEnv::Block(Disk {
            id: "bootenv".into(),
            image: cfg.boot_env_image(),
            guest,
            read_only: true,
        })
    } else {
        BootEnv::Share(Mount {
            host: cfg.boot_dir(),
            guest,
            writable: false,
        })
    }
}

/// Reject `--mount` on macOS: workspace shares ride secondary virtio-fs, which
/// HVF does not attach (the tag comes up empty and the guest mount fails). Fail
/// fast with a clear message instead of a confusing mid-boot hang.
pub(crate) fn reject_unsupported_mounts(target_os: &str, mounts: &[Mount]) -> Result<()> {
    if target_os == "macos" && !mounts.is_empty() {
        anyhow::bail!(
            "--mount / SATURN_MOUNTS is not yet supported on macOS: guest virtio-fs \
             shares beyond the root filesystem do not attach on Hypervisor.framework. \
             Omit mounts to boot."
        );
    }
    Ok(())
}

/// The per-OS userspace network backend: passt on Linux, gvproxy on macOS.
fn build_net_spec(cfg: &Config, target_os: &str) -> NetSpec {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    if target_os == "macos" {
        NetSpec::Gvproxy(GvproxySpec {
            bin: resolve_gvproxy(
                |k| std::env::var(k).ok(),
                exe_dir.as_deref(),
                |p| p.is_file(),
            ),
            vfkit_sock: cfg.gvproxy_vfkit_sock(),
            api_sock: cfg.gvproxy_api_sock(),
            config_file: cfg.gvproxy_config_file(),
            pid_file: cfg.gvproxy_pid_file(),
            log_file: cfg.gvproxy_log_file(),
        })
    } else {
        NetSpec::Passt(PasstSpec {
            bin: resolve_passt(
                |k| std::env::var(k).ok(),
                exe_dir.as_deref(),
                |p| p.is_file(),
            ),
            sock: cfg.passt_sock(),
            pid_file: cfg.passt_pid_file(),
            log_file: cfg.passt_log_file(),
        })
    }
}

/// Locate `passt`: `SATURN_PASST` → `$APPDIR/usr/bin` (AppImage) → beside the
/// running binary (extracted tarball) → `PATH` → the bare name.
fn resolve_passt(
    get_env: impl Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = get_env("SATURN_PASST") {
        return PathBuf::from(explicit);
    }
    if let Some(appdir) = get_env("APPDIR") {
        let bundled = Path::new(&appdir).join("usr/bin/passt");
        if exists(&bundled) {
            return bundled;
        }
    }
    if let Some(dir) = exe_dir {
        let sibling = dir.join("passt");
        if exists(&sibling) {
            return sibling;
        }
    }
    crate::disk::find_on_path("passt", &get_env, &exists).unwrap_or_else(|| "passt".into())
}

/// Locate `gvproxy`: `SATURN_GVPROXY` → `../libexec/gvproxy` beside the binary
/// (tarball / brew keg layout) → a sibling → `PATH` → the bare name.
fn resolve_gvproxy(
    get_env: impl Fn(&str) -> Option<String>,
    exe_dir: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = get_env("SATURN_GVPROXY") {
        return PathBuf::from(explicit);
    }
    if let Some(dir) = exe_dir {
        for rel in ["../libexec/gvproxy", "gvproxy"] {
            let candidate = dir.join(rel);
            if exists(&candidate) {
                return candidate;
            }
        }
    }
    crate::disk::find_on_path("gvproxy", &get_env, &exists).unwrap_or_else(|| "gvproxy".into())
}

/// The tenant image's `agent` uid/gid; must match the upper id in
/// [`MOUNT_IDMAP`].
const AGENT_UID: &str = "1001";

/// Idmap letting the guest `agent` write a share through as guest-root (the
/// host user). Needs guest-kernel virtiofs idmapped mounts, else read-only.
const MOUNT_IDMAP: &str = "b:0:1001:1";

/// Shell helpers `m <src> <tgt> <fstype> <flags>` / `um <tgt>` that mount and
/// unmount through the raw syscall via python's libc binding. macOS only: the
/// util-linux `mount` privilege pre-check rejects what the kernel allows there.
const MOUNT_HELPERS: &str = "m(){ python3 -c 'import ctypes,sys; \
    c=ctypes.CDLL(None,use_errno=True); \
    sys.exit(0 if c.mount(sys.argv[1].encode(),sys.argv[2].encode(),sys.argv[3].encode(),int(sys.argv[4]),None)==0 else (ctypes.get_errno() or 1))' \
    $1 $2 $3 $4; }; \
    um(){ python3 -c 'import ctypes,sys; \
    c=ctypes.CDLL(None,use_errno=True); sys.exit(0 if c.umount2(sys.argv[1].encode(),0)==0 else (ctypes.get_errno() or 1))' $1; }; ";

/// The guest's `/bin/sh -c` init line. Must stay free of `"`: libkrun wraps
/// argv in unescaped quotes on the kernel cmdline, so a quote truncates it.
/// A share that can't mount even read-only aborts init.
fn guest_init_script(
    disks: &[Disk],
    boot_env: &BootEnv,
    mounts: &[Mount],
    backend: &crate::netcfg::Backend,
) -> String {
    let mut s = String::from("set -e; ");
    let boot_dir = crate::bootenv::GUEST_BOOT_DIR;
    let env_file = crate::bootenv::ENV_FILE_NAME;
    let netcfg = crate::netcfg::SCRIPT_NAME;
    let clock_sync = crate::bootenv::CLOCK_SYNC_NAME;
    // Linux keeps the `mount` command, which the idmapped share path needs.
    let syscall_mounts = matches!(boot_env, BootEnv::Block(_));
    if syscall_mounts {
        s.push_str(MOUNT_HELPERS);
    }
    s.push_str(&format!(
        "{} || exit 1; {} || exit 1; ",
        if syscall_mounts {
            "m tmpfs /run tmpfs 0"
        } else {
            "mount -t tmpfs tmpfs /run"
        },
        if syscall_mounts {
            "m tmpfs /tmp tmpfs 0"
        } else {
            "mount -t tmpfs tmpfs /tmp"
        }
    ));
    s.push_str("chmod 0755 /run; chmod 1777 /tmp; cp -a /etc /run/etc-seed; ");
    s.push_str(if syscall_mounts {
        "m tmpfs /etc tmpfs 0 || exit 1; "
    } else {
        "mount -t tmpfs tmpfs /etc || exit 1; "
    });
    s.push_str("cp -a /run/etc-seed/. /etc/; rm -r /run/etc-seed; ");
    // MS_RDONLY, passed to mount(2) by the helper.
    let ro_flag = 1;
    let mount = |src: &str, tgt: &str, fstype: &str, flags: u32| -> String {
        if syscall_mounts {
            format!("m {src} {tgt} {fstype} {flags}")
        } else if flags & 1 != 0 {
            format!("mount -t {fstype} {src} {tgt} -o ro")
        } else {
            format!("mount -t {fstype} {src} {tgt}")
        }
    };
    let umount = |tgt: &str| -> String {
        if syscall_mounts {
            format!("um {tgt}")
        } else {
            format!("umount {tgt}")
        }
    };

    // Unmount the boot env carrier before starting the guest entrypoint.
    // A missing carrier aborts init; the netcfg script on it is best-effort.
    let mount_boot = match boot_env {
        // Added to libkrun after the data disks: /dev/vd + disks.len().
        BootEnv::Block(_) => {
            let dev = format!("/dev/vd{}", (b'a' + disks.len() as u8) as char);
            mount(&dev, boot_dir, "ext4", ro_flag)
        }
        BootEnv::Share(_) => format!("mount -t virtiofs bootenv {boot_dir} -o ro"),
    };
    s.push_str(&format!(
        "mkdir -p {boot_dir}; \
         {mount_boot} || exit 1; \
         . {boot_dir}/{env_file} || exit 1; \
         python3 {boot_dir}/{netcfg} 2>/dev/null || true; \
         cp {boot_dir}/{clock_sync} /run/{clock_sync} || true; \
         {copy_custody}{umount_boot} || exit 1; ",
        copy_custody = if matches!(boot_env, BootEnv::Share(_)) {
            "(umask 077; cat /run/saturn-boot/canvas-custody > /run/saturn-canvas-custody) || exit 1; "
        } else { "" },
        umount_boot = umount(boot_dir),
    ));
    for (i, disk) in disks.iter().enumerate() {
        let dev = format!("/dev/vd{}", (b'a' + i as u8) as char);
        let guest = disk.guest.display();
        s.push_str(&format!(
            "mkdir -p {guest}; {} || exit 1; ",
            mount(&dev, &guest.to_string(), "ext4", 0)
        ));
    }
    if !mounts.is_empty() {
        // util-linux applies the idmap through a userns it opens via /proc.
        s.push_str("mount -t proc proc /proc 2>/dev/null || true; ");
        for (i, m) in mounts.iter().enumerate() {
            // UTF-8-validated at parse time; single-quote-escaped so a host-derived
            // guest path cannot inject shell commands here.
            let guest = crate::mounts::sh_quote(m.guest.to_str().unwrap());
            if m.writable {
                // FUSE INIT is async: a direct idmapped mount races SB_I_NOIDMAP on
                // the fresh superblock, so mount plain, then bind-attach the idmap.
                // Verify root uid; else visible ro fallback (stacked: 2 umounts).
                s.push_str(&format!(
                    "mkdir -p {guest}; \
                     mount -t virtiofs mnt{i} {guest} 2>/dev/null \
                     && mount --bind {guest} {guest} -o X-mount.idmap={MOUNT_IDMAP} \
                     2>/dev/null \
                     && [ x$(stat -c %u {guest} 2>/dev/null) = x{AGENT_UID} ] \
                     || {{ umount {guest} 2>/dev/null; umount {guest} 2>/dev/null; \
                     mount -t virtiofs mnt{i} {guest} -o ro; }} \
                     || exit 1; "
                ));
            } else {
                // Read-only shares work without the idmap (reads via file perms);
                // the idmapped bind is best-effort so listings show agent uids.
                s.push_str(&format!(
                    "mkdir -p {guest}; \
                     mount -t virtiofs mnt{i} {guest} -o ro || exit 1; \
                     mount --bind {guest} {guest} -o ro,X-mount.idmap={MOUNT_IDMAP} \
                     2>/dev/null || true; "
                ));
            }
        }
    }

    s.push_str("echo 127.0.0.1 localhost >> /etc/hosts; ");
    s.push_str("echo ::1 localhost >> /etc/hosts; ");
    s.push_str(&crate::netcfg::resolv_conf_cmd(backend));
    let clock_backend = if syscall_mounts { "hvf" } else { "kvm" };
    s.push_str(&format!(
        "{} 2>/dev/null || true; python3 -I /run/{clock_sync} {clock_backend} || true; ",
        mount("sysfs", "/sys", "sysfs", ro_flag)
    ));
    s.push_str("exec /usr/local/bin/entrypoint.sh");
    s
}

/// x86 kernel cmdline size limit; libkrun ships the init script + env through it.
const CMDLINE_MAX: usize = 2048;
/// Base cmdline + `init=` + `KRUN_INIT=` + separators, measured with margin.
const CMDLINE_OVERHEAD: usize = 256;

/// Fail before boot when the init script would overflow the guest kernel
/// cmdline: the kernel truncates it silently and guest init never runs.
pub(crate) fn check_cmdline_budget(spec: &VmSpec) -> Result<()> {
    // Each argv entry rides as `"arg" ` (+3). Only the one sentinel envp entry
    // still rides the cmdline; its bytes are folded into CMDLINE_OVERHEAD.
    let args: usize = spec.entrypoint.iter().skip(1).map(|a| a.len() + 3).sum();
    let total = CMDLINE_OVERHEAD + args;
    if total > CMDLINE_MAX {
        anyhow::bail!(
            "boot configuration needs ~{total} bytes of guest kernel cmdline \
             (limit {CMDLINE_MAX}) — remove --mount entries or shorten guest paths"
        );
    }
    Ok(())
}

/// Compose the operator note surfaced to agents in their system prompt, listing
/// each active host mount at its guest path with its read/write mode. `None` when
/// there are no mounts, so the note key stays absent and the prompt is unchanged.
fn mounts_note(mounts: &[Mount]) -> Option<String> {
    if mounts.is_empty() {
        return None;
    }
    let list = mounts
        .iter()
        .map(|m| {
            let mode = if m.writable {
                "read-write"
            } else {
                "read-only"
            };
            format!("{} ({mode})", m.guest.display())
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Real host directories from the operator machine are mounted at: {list}. \
         You can read and write them directly at those absolute paths."
    ))
}

/// The loud per-mount boot warning: local shares are never default-on, so make
/// each one impossible to miss.
fn mount_warning(m: &Mount) -> String {
    let verb = if m.writable { "read AND WRITE" } else { "read" };
    format!(
        "WARNING: agents can now {verb} the host directory {} (mounted at {} in the guest)",
        m.host.display(),
        m.guest.display()
    )
}

/// Non-loopback bind exposes an unauthenticated Saturn beyond this host, at an
/// address `app_url()` (fixed at `localhost`) doesn't advertise — the one
/// boot-time warning line for that case, `None` on the loopback default.
pub(crate) fn bind_exposure_warning(bind: Ipv4Addr, port: u16) -> Option<String> {
    if bind.is_loopback() {
        return None;
    }
    let reach = if bind.is_unspecified() {
        format!("on every interface (http://<this host's ip>:{port})")
    } else {
        format!("at http://{bind}:{port}")
    };
    Some(format!(
        "warning: --bind {bind} — Saturn is also reachable {reach} with no \
         authentication; anyone on that network can use it."
    ))
}

/// Boot health-poll budget. Cold boot + Saturn migrations + Caddy can take a
/// while on first run.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2100);
const HEALTH_INTERVAL: Duration = Duration::from_secs(2);

/// Outcome of [`precheck_up`]: whether a boot should proceed.
#[derive(Debug)]
pub enum Precheck {
    Proceed,
    AlreadyRunning,
}

/// Fast pre-boot gate. Run before the browser fork so we never strand a detached
/// health-poller for a boot that won't happen (busy port, or already up).
pub fn precheck_up(cfg: &Config) -> Result<Precheck> {
    let rt = host_runtime(cfg);
    if rt.is_running() {
        println!("already running → {}", cfg.app_url());
        return Ok(Precheck::AlreadyRunning);
    }
    // A stray host listener on any forwarded address would shadow the guest
    // and serve host data on the Saturn tab; probe every one before the pull.
    for bind in precheck_probe_addrs(cfg) {
        match health::port_in_use(bind, cfg.port) {
            health::PortProbe::Free => {}
            health::PortProbe::Busy => anyhow::bail!(
                "port {p} is already held by a host process on {bind} — stop it \
                 (e.g. the local dev stack on :{p}) or boot on another port with \
                 `--port <free port>`. The guest's port is forwarded from this \
                 host port, so a conflicting host-loopback listener would shadow \
                 the microVM.",
                p = cfg.port
            ),
            health::PortProbe::Privileged => anyhow::bail!(
                "port {p} needs root to bind on this host; pick a port above \
                 1023 with `--port <port>`",
                p = cfg.port
            ),
            health::PortProbe::Unassignable => anyhow::bail!(
                "address {bind} is not assigned to this host (SATURN_BIND / \
                 --bind); pick an interface address that exists"
            ),
        }
    }
    Ok(Precheck::Proceed)
}

/// Every address the app port will be bound on, plus loopback for a wildcard
/// bind: BSD/macOS `SO_REUSEADDR` lets `0.0.0.0` coexist with a loopback
/// listener that would then shadow the guest.
pub(crate) fn precheck_probe_addrs(cfg: &Config) -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = app_port_maps(cfg).iter().map(|m| m.bind).collect();
    if cfg.bind.is_unspecified() {
        addrs.push(Ipv4Addr::LOCALHOST);
    }
    addrs
}

pub fn check_source_trust(cfg: &Config) -> Result<()> {
    crate::mounts::validate_sources(
        &cfg.mounts,
        &[
            cfg.image_dir
                .parent()
                .context("image cache has no parent")?
                .to_path_buf(),
            cfg.data_dir.clone(),
            cfg.run_dir.clone(),
            cfg.secrets_file
                .parent()
                .context("secrets have no parent")?
                .to_path_buf(),
            std::env::current_exe()?
                .parent()
                .context("launcher has no parent")?
                .to_path_buf(),
        ],
    )
}

/// Pull (if needed), boot the microVM, wait for health, print the URL.
pub fn up(cfg: &Config) -> Result<()> {
    // Re-gate defensively; `main` already prechecked before forking the opener.
    if let Precheck::AlreadyRunning = precheck_up(cfg)? {
        return Ok(());
    }
    // Fail before any work when the config asks for something this platform can't
    // do (macOS + `--mount`), so the user gets a clear message, not a boot hang.
    reject_unsupported_mounts(std::env::consts::OS, &cfg.mounts)?;
    let rt = host_runtime(cfg);

    // First run generates + persists the secret pair; later runs reuse it.
    let secrets = Secrets::ensure(&cfg.secrets_file)?;
    crate::image::prepare_rootfs(&cfg.image, &cfg.image_dir, &cfg.image_version_file())?;
    check_source_trust(cfg)?;
    warn_on_version_skew(cfg);

    #[cfg(target_os = "linux")]
    anyhow::ensure!(cfg.image_dir.join("usr/local/share/saturn-canvas-custody-v1").is_file(),
        "tenant image does not support Linux data custody — install the paired image with `saturn update`");
    #[cfg(target_os = "linux")]
    let data = crate::image_custody::boot(&cfg.data_dir, cfg.data_size_gib)?;
    #[cfg(not(target_os = "linux"))]
    crate::disk::ensure_ext4(&cfg.data_image(), cfg.data_size_gib)?;

    crate::logs::rotate_prev_log(&cfg.log_file());

    let mut spec = build_vm_spec(cfg, &secrets, &cfg.image_dir);
    check_cmdline_budget(&spec)?;
    let boot_dir = match &mut spec.boot_env {
        BootEnv::Share(share) => {
            #[cfg(target_os = "linux")]
            {
                let boot = crate::image_custody::nonce()?;
                let path = data.stage_path(&cfg.run_dir)?;
                if let Err(err) = crate::bootenv::stage_custody(&path, &data.boot_record(&boot)) {
                    let _ = crate::bootenv::cleanup_custody(&path);
                    return Err(err);
                }
                spec.disks[0].image = data.attach_path();
                share.host = path;
            }
            share.host.clone()
        }
        BootEnv::Block(_) => cfg.boot_dir(),
    };
    let boot_env_image = cfg.boot_env_image();
    if let Err(e) = stage_and_boot(&boot_dir, &spec, &rt) {
        scrub_boot_secrets(&boot_dir, &boot_env_image);
        return Err(e);
    }
    // The forked Linux VM inherited the lock descriptor; never unlock it here.

    if let Some(w) = bind_exposure_warning(cfg.bind, cfg.port) {
        eprintln!("{w}");
    }
    println!("booting — waiting for {}…", cfg.app_url());
    // Remove the staged env AND (macOS) the block image once the guest has read
    // them, on the healthy and the timed-out path alike.
    let healthy = await_health_then_cleanup(
        &boot_dir,
        || {
            health::wait_healthy(
                cfg.bind,
                cfg.port,
                "/health",
                HEALTH_TIMEOUT,
                HEALTH_INTERVAL,
            )
        },
        |dir| scrub_boot_secrets(dir, &boot_env_image),
    );
    #[cfg(target_os = "linux")]
    drop(data);
    if healthy {
        // The browser opener was already forked (before the user-namespace switch)
        // and is waiting on this same health signal — nothing to launch here.
        println!("up → {}", cfg.app_url());
        Ok(())
    } else {
        anyhow::bail!(
            "timed out waiting for the guest to become healthy — see logs: {}",
            cfg.log_file().display()
        );
    }
}

/// Stage the plaintext boot env and boot the VM. The caller scrubs the staged
/// secrets on ANY error here.
fn stage_and_boot(boot_dir: &Path, spec: &VmSpec, rt: &impl Runtime) -> Result<()> {
    crate::bootenv::stage(boot_dir, &spec.env)?;
    crate::bootenv::stage_netcfg(boot_dir, &crate::netcfg::guest_script(spec.net.backend()))?;
    crate::bootenv::stage_clock_sync(boot_dir)?;
    if let BootEnv::Block(disk) = &spec.boot_env {
        crate::disk::build_bootenv_image(boot_dir, &disk.image)?;
    }
    for m in &spec.mounts {
        eprintln!("{}", mount_warning(m));
    }
    if !spec.mounts.is_empty() {
        eprintln!(
            "  note: agents can always read a share; writing it back to the host needs \
             guest-kernel idmapped-mount support, else the share mounts read-only."
        );
    }
    rt.boot(spec)
}

/// Wait for the guest to source its boot env, then delete the host stage;
/// returns whether the guest became healthy. Cleaning earlier races guest init,
/// and `cleanup` also runs on timeout so no plaintext secret stays staged.
fn await_health_then_cleanup(
    boot_dir: &Path,
    wait_healthy: impl FnOnce() -> bool,
    cleanup: impl FnOnce(&Path),
) -> bool {
    let healthy = wait_healthy();
    cleanup(boot_dir);
    healthy
}

/// Delete every host-side carrier of the plaintext boot env: the staged files
/// and, on macOS, the block image (absent on Linux). The attached macOS block
/// device stays guest-root readable, guarded by its root-only device node.
fn scrub_boot_secrets(boot_dir: &Path, image: &Path) {
    crate::bootenv::cleanup(boot_dir);
    let _ = fs::remove_file(image);
}

/// Whether any rootfs tree exists, sealed or not; boot trust uses the seal.
fn is_rootfs_present(image_dir: &Path) -> bool {
    fs::read_dir(image_dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

/// Whether the microVM backend is up.
pub(crate) fn vm_running(cfg: &Config) -> bool {
    host_runtime(cfg).is_running()
}

/// Stop the microVM if running.
pub fn down(cfg: &Config) -> Result<()> {
    let rt = host_runtime(cfg);
    let was_running = rt.is_running();
    // shutdown() clears a stale pidfile too, so call it either way.
    rt.shutdown()?;
    println!(
        "{}",
        if was_running {
            "stopped."
        } else {
            "not running."
        }
    );
    Ok(())
}

/// Report running state, paths, what's provisioned, a live health probe, and the
/// installed image's version.
pub fn status(cfg: &Config) -> Result<()> {
    let rt = host_runtime(cfg);
    let running = rt.is_running();
    println!("status   : {}", running_label(running));
    println!("url      : {}", cfg.app_url());
    // One-shot live probe — a pidfile can be "running" while the guest is mid-boot
    // or wedged, so report what the port actually answers right now.
    let healthy = health::is_healthy(cfg.bind, cfg.port, "/health");
    println!("health   : {}", health_label(healthy));
    println!("data dir : {}", cfg.data_dir.display());
    for m in &cfg.mounts {
        println!(
            "mount    : {} → {} ({})",
            m.host.display(),
            m.guest.display(),
            if m.writable { "rw" } else { "ro" }
        );
    }
    println!(
        "secrets  : {} ({})",
        cfg.secrets_file.display(),
        if cfg.secrets_file.exists() {
            "present"
        } else {
            "none"
        }
    );
    println!("image    : {}", cfg.image);
    println!("version  : {}", status_version(cfg));
    println!("{}", launcher_line());
    warn_on_version_skew(cfg);
    Ok(())
}

/// The status line the release smoke greps verbatim (`launcher : <ver>`).
pub(crate) fn launcher_line() -> String {
    format!("launcher : {}", env!("SATURN_VERSION"))
}

/// Version line for `status`: the version recorded at pull time, else the image
/// ref's tag proxy (a rootfs pulled by a launcher that predates recording).
fn status_version(cfg: &Config) -> String {
    recorded_image_version(cfg).unwrap_or_else(|| image_version(&cfg.image).to_string())
}

/// The version recorded by the last pull/update, if any.
fn recorded_image_version(cfg: &Config) -> Option<String> {
    let raw = fs::read_to_string(cfg.image_version_file()).ok()?;
    let v = raw.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// The image line of the `-V` report: recorded at pull, refreshed by update.
pub fn image_version_report(cfg: &Config) -> String {
    match recorded_image_version(cfg) {
        Some(v) => format!("saturn image {v}"),
        None if is_rootfs_present(&cfg.image_dir) => {
            "saturn image unknown (pulled by an older launcher; run 'saturn update')".into()
        }
        None => "saturn image none (run 'saturn up' to pull one)".into(),
    }
}

pub(crate) fn running_label(running: bool) -> &'static str {
    if running {
        "running"
    } else {
        "not running"
    }
}

pub(crate) fn health_label(healthy: bool) -> &'static str {
    if healthy {
        "healthy"
    } else {
        "unreachable"
    }
}

/// The image tag as a version proxy; the whole ref when untagged or
/// digest-pinned. A `/` after the last colon means a registry port, not a tag.
fn image_version(image: &str) -> &str {
    if image.contains('@') {
        return image;
    }
    match image.rsplit_once(':') {
        Some((_, tag)) if !tag.contains('/') => tag,
        _ => image,
    }
}

/// Re-pull the image to the latest published bytes; the `/data` image is not
/// part of the rootfs and stays untouched.
pub fn update(cfg: &Config) -> Result<()> {
    // The re-pull deletes the rootfs the running guest is served from over
    // virtiofs — updating under a live VM would yank its root filesystem.
    if host_runtime(cfg).is_running() {
        anyhow::bail!("saturn is running — run `saturn down` first, then `saturn update`");
    }
    println!("pulling {}…", cfg.image);
    let pulled =
        crate::image::pull_and_unpack(&cfg.image, &cfg.image_dir, &cfg.image_version_file());
    if let Ok(version) = &pulled {
        println!("updated → {} (image {version})", cfg.image_dir.display());
    }
    let (line, is_warning, out) = update_flow(pulled, || {
        crate::selfupdate::self_update(env!("SATURN_VERSION"))
    });
    if is_warning {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
    out
}

/// `update`'s decision core: the self-update runs regardless of the pull
/// result (launcher repair must not depend on the registry), and the pull
/// error is what the command returns.
fn update_flow(
    pulled: Result<String>,
    self_update: impl FnOnce() -> Result<crate::selfupdate::Outcome>,
) -> (String, bool, Result<()>) {
    let result = self_update();
    let is_warning = result.is_err();
    (selfupdate_summary(&result), is_warning, pulled.map(|_| ()))
}

/// One printable line per outcome; an Err is loud but never fails `update`.
pub(crate) fn selfupdate_summary(result: &Result<crate::selfupdate::Outcome>) -> String {
    use crate::selfupdate::Outcome;
    match result {
        Ok(Outcome::Updated { from, to }) => {
            format!("launcher updated {from} → {to} (takes effect on the next saturn command)")
        }
        Ok(Outcome::UpToDate { version }) => format!("launcher {version} is current"),
        Ok(Outcome::Brew) => "launcher is Homebrew-managed — run `brew upgrade saturn`".into(),
        Ok(Outcome::ExtractAndRun) => format!(
            "running from an extracted AppImage — self-update can't verify the install \
             target; reinstall: curl -fsSL https://raw.githubusercontent.com/{}/main/install.sh | bash",
            crate::selfupdate::REPO
        ),
        Ok(Outcome::Unmanaged) => {
            "launcher is not a release install — skipping launcher self-update".into()
        }
        Ok(Outcome::UnsupportedPlatform) => {
            "no launcher release asset for this platform — skipping self-update".into()
        }
        Err(e) => format!(
            "warning: launcher self-update failed: {e:#} — retry `saturn update` later, or \
             reinstall: curl -fsSL https://raw.githubusercontent.com/{}/main/install.sh | bash",
            crate::selfupdate::REPO
        ),
    }
}

/// The `-V` report: the launcher's own version plus the image line.
pub fn full_version_report(cfg: &Config) -> String {
    format!(
        "saturn-selfhost {}\n{}",
        env!("SATURN_VERSION"),
        image_version_report(cfg)
    )
}

/// Some(warning) when this launcher provably predates the pulled image.
pub fn version_skew_warning(launcher: &str, image: &str) -> Option<String> {
    let l = crate::selfupdate::parse_version(launcher)?;
    let i = crate::selfupdate::parse_version(image)?;
    (l < i).then(|| {
        format!(
            "warning: launcher {launcher} is older than image {image} — run \
             `saturn update` to update both"
        )
    })
}

/// Dev builds are exempt: their crate version lags releases by design.
fn skew_line(is_release: bool, launcher: &str, image: Option<&str>) -> Option<String> {
    if !is_release {
        return None;
    }
    version_skew_warning(launcher, image?)
}

fn warn_on_version_skew(cfg: &Config) {
    let image = recorded_image_version(cfg);
    if let Some(w) = skew_line(
        crate::selfupdate::is_release_install(),
        env!("SATURN_VERSION"),
        image.as_deref(),
    ) {
        eprintln!("{w}");
    }
}

/// Reject root/home traversal without following a final symlink for deletion.
pub(crate) fn is_dangerous_data_dir(data_dir: &Path, home: Option<&Path>) -> Result<bool> {
    if !data_dir.is_absolute() || data_dir.parent().is_none() || home == Some(data_dir) {
        return Ok(true);
    }
    match fs::symlink_metadata(data_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("cannot inspect data dir before deletion"),
    }
    let target = fs::canonicalize(data_dir).context("cannot resolve data dir before deletion")?;
    if target.parent().is_none() {
        return Ok(true);
    }
    let home = home
        .map(fs::canonicalize)
        .transpose()
        .context("cannot resolve home before deletion")?;
    Ok(home.as_deref() == Some(target.as_path()))
}

/// Stop, then delete the persistent state and secrets — clean slate.
pub fn nuke(cfg: &Config) -> Result<()> {
    let home = directories::BaseDirs::new();
    nuke_with_shutdown(cfg, home.as_ref().map(|b| b.home_dir()), || down(cfg))
}

fn nuke_with_shutdown(
    cfg: &Config,
    home: Option<&Path>,
    shutdown: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if is_dangerous_data_dir(&cfg.data_dir, home)? {
        anyhow::bail!(
            "refusing to delete suspicious data dir {} (root, relative, or home itself)",
            cfg.data_dir.display()
        );
    }
    shutdown()?;
    #[cfg(target_os = "linux")]
    let custody = crate::image_custody::lock_for_removal(&cfg.data_dir)?;
    #[cfg(target_os = "linux")]
    if let Some((_, image)) = &custody {
        crate::image_custody::cleanup_for_removal(&cfg.run_dir, image.as_ref())?;
    }
    if cfg.secrets_file.exists() {
        fs::remove_file(&cfg.secrets_file)?;
        println!("removed {}", cfg.secrets_file.display());
    }
    // A crashed `up` (pre-health) can strand the plaintext boot-env carriers in
    // the run dir; nuke targets a different dir, so purge them explicitly.
    scrub_boot_secrets(&cfg.boot_dir(), &cfg.boot_env_image());
    if cfg.data_dir.exists() {
        // Guest data lives in host-owned image files, so a plain remove suffices.
        match fs::remove_dir_all(&cfg.data_dir) {
            Ok(()) => println!("removed {}", cfg.data_dir.display()),
            Err(e) => println!("could not fully remove {} ({e})", cfg.data_dir.display()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
