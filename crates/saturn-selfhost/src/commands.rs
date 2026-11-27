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
/// The env list and entrypoint are the load-bearing contract with the tenant
/// image: `ROLE=tenant` selects the supervisor path, the DB paths point into the
/// root-only `/data/state` dir (agent-unreadable). `/data` is a guest-owned ext4
/// block device (so the `agent` user can own files rootless); the entrypoint
/// sources the boot env share, mounts `/data`, makes `/tmp` a tmpfs
/// (agent-writable without touching the read-only virtiofs rootfs), and seeds
/// `localhost` into `/etc/hosts` (the guest has none) before exec-ing the image
/// entrypoint. A single `/bin/sh -c` string because libkrun rejects multi-line
/// argv.
///
/// The env never rides argv/envp: libkrun serializes both onto the world-readable
/// guest kernel cmdline, so the secrets are staged into a `0600` file on
/// [`VmSpec::boot_env`] and sourced by the init preamble instead.
pub(crate) fn build_vm_spec(cfg: &Config, secrets: &Secrets, rootfs: &Path) -> VmSpec {
    let mut cfg = cfg.clone();
    // Short-circuit: don't probe the port when the feature is already off.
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

/// Locate `passt`, the host-side userspace-network backend. Resolution mirrors
/// `disk::resolve_mkfs`: `SATURN_PASST` env override → the copy bundled in the
/// packaged app (`$APPDIR/usr/bin`, set by the AppImage runtime / AppRun) → the
/// same bundled copy relative to the running binary (extracted tarball) → each
/// `PATH` entry → the bare name (preserving a plain "not found" failure).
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
    for entry in get_env("PATH").unwrap_or_default().split(':') {
        if entry.is_empty() {
            continue;
        }
        let candidate = Path::new(entry).join("passt");
        if exists(&candidate) {
            return candidate;
        }
    }
    PathBuf::from("passt")
}

/// Locate `gvproxy`, the macOS userspace-network backend. Resolution mirrors
/// `resolve_passt` minus the AppImage step (no AppDir on macOS): `SATURN_GVPROXY`
/// env override → the bundled copy at `../libexec/gvproxy` relative to the binary
/// (the tarball / brew keg layout is `bin/saturn` + `libexec/gvproxy`) → a sibling
/// `gvproxy` → each `PATH` entry → the bare name (preserving a "not found").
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
    for entry in get_env("PATH").unwrap_or_default().split(':') {
        if entry.is_empty() {
            continue;
        }
        let candidate = Path::new(entry).join("gvproxy");
        if exists(&candidate) {
            return candidate;
        }
    }
    PathBuf::from("gvproxy")
}

/// The tenant image's `agent` user uid/gid. A writable share's root must remap to
/// this id for the agent to own host files; must match the upper id in
/// [`MOUNT_IDMAP`].
const AGENT_UID: &str = "1001";

/// Idmap that lets the guest `agent` user (uid/gid 1001 in the tenant image) write
/// a share through as guest-root, which our single host uid_map maps to the host
/// user. Requires guest-kernel virtiofs idmapped-mount support; where that's
/// absent the share can't attach the idmapping and falls back to read-only.
const MOUNT_IDMAP: &str = "b:0:1001:1";

/// The guest's `/bin/sh -c` line: source the boot env share (then unmount it so no
/// secret outlives init), mount each block disk at its guest path (first disk =
/// `/dev/vda`, in add order), mount each virtio-fs share (idmapped so the agent
/// can write, else read-only), give `/tmp` a tmpfs, seed `/etc/hosts`, then exec
/// the image entrypoint. A share that can't mount even read-only aborts init.
///
/// The boot env share is tagged `bootenv`; the user share tags (`mnt0`, `mnt1`,
/// …) must match the add order in the libkrun boot. The script must stay free of
/// `"`: libkrun ships argv on the kernel cmdline wrapped in unescaped quotes, so
/// an embedded quote truncates the script.
/// Shell helpers `m <src> <tgt> <fstype> <flags>` / `um <tgt>` that mount and
/// unmount through the raw syscall via python's libc binding. Single-quoted and
/// argv-driven so the string carries no double-quote (libkrun rejects `"` in the
/// guest kernel cmdline). Used only on macOS, where the util-linux `mount`
/// command's privilege pre-check rejects the mount the kernel would allow.
const MOUNT_HELPERS: &str = "m(){ python3 -c 'import ctypes,sys; \
    c=ctypes.CDLL(None,use_errno=True); \
    sys.exit(0 if c.mount(sys.argv[1].encode(),sys.argv[2].encode(),sys.argv[3].encode(),int(sys.argv[4]),None)==0 else (ctypes.get_errno() or 1))' \
    $1 $2 $3 $4; }; \
    um(){ python3 -c 'import ctypes,sys; \
    c=ctypes.CDLL(None,use_errno=True); sys.exit(0 if c.umount2(sys.argv[1].encode(),0)==0 else (ctypes.get_errno() or 1))' $1; }; ";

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
    // On macOS the guest runs the workload with an euid the util-linux `mount`
    // command's own privilege pre-check rejects ("must be superuser") even though
    // the kernel grants the mount() syscall. So macOS drives its (block-device)
    // mounts through the raw syscall via two python shell helpers; Linux keeps the
    // battle-tested `mount` command (needed for the idmapped --mount path).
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

    // Boot env preamble: mount the 0600 env file's carrier, source it, unmount —
    // closing the window before any Saturn process (or the agent) can start. The
    // secrets thus never reach argv/envp (which libkrun leaks onto the guest
    // kernel cmdline) nor outlive this line. A missing/unmountable carrier aborts
    // init. The netcfg script (no secret) rides the same carrier and brings the
    // netns up before unmount — best-effort, a failure only costs egress.
    let mount_boot = match boot_env {
        // A Block boot-env is added to libkrun after the data disks, so its device
        // node is /dev/vd + disks.len().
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
    // The image ships no resolver; seed the backend's nameservers so the guest
    // can resolve LLM/integration hosts.
    s.push_str(&crate::netcfg::resolv_conf_cmd(backend));
    // The PL031 RTC serves live host wall-clock on every read, but the guest
    // kernel only reads it at boot — host sleep pauses the guest counter and
    // the clock drifts behind until reboot. Resync through sysfs every 60s;
    // gated on the rtc node so kernels without one (x86/KVM) boot unchanged.
    s.push_str(&format!(
        "{} 2>/dev/null || true; ",
        mount("sysfs", "/sys", "sysfs", ro_flag)
    ));
    s.push_str(
        "R=/sys/class/rtc/rtc0/since_epoch; \
         if [ -r $R ]; then date -u -s @$(cat $R) >/dev/null 2>&1; \
         while :; do sleep 60; date -u -s @$(cat $R) >/dev/null 2>&1; done & fi; ",
    );
    s.push_str("exec /usr/local/bin/entrypoint.sh");
    s
}

/// x86 kernel cmdline size limit; libkrun ships the init script + env through it.
const CMDLINE_MAX: usize = 2048;
/// Base cmdline + `init=` + `KRUN_INIT=` + separators, measured with margin.
const CMDLINE_OVERHEAD: usize = 256;

/// Fail before boot when the spec would overflow the guest kernel cmdline — the
/// kernel truncates it silently and the guest init then never runs.
///
/// The env is delivered over the boot share, not argv/envp, so only the init
/// script (the sole argv entry) rides the cmdline — the budget shrinks
/// accordingly and mounts only cost their guest-path bytes in the init script.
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
    // Fail fast on a busy port before the expensive pull: booting onto a taken
    // port would hang the health wait, and — because passt forwards the host port
    // straight into the guest — a stray host-loopback listener there (e.g. a dev
    // `./dev.sh` Saturn on :3000, or a `dx serve`) would shadow the guest and
    // serve host data on the Saturn tab. Every address this boot would forward
    // the app port on (loopback always, plus a non-loopback `--bind`) must be
    // probed, or a stray listener on the un-probed one shadows the guest.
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

    rotate_prev_log(&cfg.log_file());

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

/// Stage the plaintext boot env (secrets file, netcfg, macOS block image) and
/// boot the VM. Split out of `up` so its caller can scrub the staged secrets on
/// ANY error here — every step from the first `stage` onward has written or is
/// about to write plaintext to the run dir.
fn stage_and_boot(boot_dir: &Path, spec: &VmSpec, rt: &impl Runtime) -> Result<()> {
    // The guest sources this over its boot-env carrier, never off the cmdline.
    crate::bootenv::stage(boot_dir, &spec.env)?;
    crate::bootenv::stage_netcfg(boot_dir, &crate::netcfg::guest_script(spec.net.backend()))?;
    // macOS carries the staged env over a virtio-block image (HVF attaches only
    // the root virtio-fs tag), built fresh from the staging dir each boot.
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

/// Wait for the guest to source its boot-env share, then delete the host stage.
///
/// `rt.boot` only forks the VM child, so the host `env.sh` must survive until the
/// guest's init has sourced it — cleaning before health resolves races the guest
/// and it sees "No such file". `cleanup` runs on both the healthy and timeout
/// paths so a stalled boot never leaves plaintext secrets staged. Returns whether
/// the guest became healthy.
fn await_health_then_cleanup(
    boot_dir: &Path,
    wait_healthy: impl FnOnce() -> bool,
    cleanup: impl FnOnce(&Path),
) -> bool {
    let healthy = wait_healthy();
    cleanup(boot_dir);
    healthy
}

/// Delete every host-side carrier of the plaintext boot env: the staged env
/// files (`env.sh`, netcfg) and, on macOS, the block image. `image` is absent on
/// Linux, so its removal is a harmless no-op there.
///
/// Note the macOS block *device* stays attached and remountable by guest-root for
/// the VM's life — that copy is guarded by its root-only device node, the same
/// boundary as the `/data/state` DB, not by this removal. This only clears the
/// host-side image file so no plaintext secret persists on host disk past `up`.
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

/// The image tag (after the last `:`) as a version proxy. Falls back to the whole
/// ref when untagged — and a registry `host:port` with no tag would have no usable
/// tag, so guard on a `/` after the colon to avoid mistaking a port for a tag. A
/// digest-pinned ref (`…@sha256:…`) has no tag either; report the whole ref rather
/// than the digest hex, which is not a meaningful version.
fn image_version(image: &str) -> &str {
    if image.contains('@') {
        return image;
    }
    match image.rsplit_once(':') {
        Some((_, tag)) if !tag.contains('/') => tag,
        _ => image,
    }
}

/// Tail the guest console log; `follow` keeps polling, restarting from the
/// top when the file shrinks (libkrun truncate-recreates it at VM start).
pub fn logs(cfg: &Config, lines: usize, follow: bool) -> Result<()> {
    tail_log(&cfg.log_file(), lines, follow)
}

/// Print the last `lines` of `path`; `follow` polls like `tail -F`.
pub fn tail_log(path: &Path, lines: usize, follow: bool) -> Result<()> {
    let mut pos = match fs::read_to_string(path) {
        Ok(body) => {
            for line in tail_lines(&body, lines) {
                println!("{line}");
            }
            body.len() as u64
        }
        Err(_) => {
            println!("no log yet at {}", path.display());
            0
        }
    };
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if len < pos {
            pos = 0;
        }
        if len > pos {
            use std::io::{Read, Seek, SeekFrom, Write};
            let Ok(mut f) = fs::File::open(path) else {
                continue;
            };
            if f.seek(SeekFrom::Start(pos)).is_err() {
                continue;
            }
            let mut buf = String::new();
            // A mid-write multibyte char fails the read; retry next poll.
            if f.read_to_string(&mut buf).is_ok() {
                print!("{buf}");
                let _ = std::io::stdout().flush();
                pos = len;
            }
        }
    }
}

/// Last `n` lines of `body`, in order.
fn tail_lines(body: &str, n: usize) -> Vec<&str> {
    let mut v: Vec<&str> = body.lines().rev().take(n).collect();
    v.reverse();
    v
}

/// Preserve the previous boot's console: `vm.log` → `vm.log.1` (best-effort).
pub(crate) fn rotate_prev_log(path: &Path) {
    let _ = fs::rename(path, path.with_extension("log.1"));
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
mod tests {
    use super::*;

    /// A unique scratch dir under the system temp dir for filesystem-touching tests.
    fn tmp_scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("saturn-cmd-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    use std::path::{Path, PathBuf};

    fn test_cfg() -> Config {
        Config {
            port: 9000,
            bind: Ipv4Addr::LOCALHOST,
            data_dir: PathBuf::from("/home/u/.saturn"),
            secrets_file: PathBuf::from("/home/u/.config/saturn-selfhost/secrets.env"),
            // Never a real path: precheck reads run_dir's pidfile, so a live
            // VM on this machine would flip is_running under the tests.
            run_dir: PathBuf::from("/nonexistent/run/saturn-selfhost"),
            image_dir: PathBuf::from("/home/u/.cache/saturn-selfhost/rootfs"),
            image: "ghcr.io/zer0dot/saturn-tenant:latest".into(),
            cpus: 4,
            mem_mib: 4096,
            mounts: vec![],
            rust_log: None,
            external_base_url: None,
            cap: None,
            tool_rounds: None,
            max_concurrent: None,
            data_size_gib: None,
            codex_oauth: true,
        }
    }

    fn cfg_with_mounts(mounts: Vec<Mount>) -> Config {
        Config {
            mounts,
            ..test_cfg()
        }
    }

    fn fixed_secrets() -> Secrets {
        Secrets {
            session_secret: "aa".repeat(32),
            credentials_key: "bb".repeat(32),
            operator_token: "cc".repeat(32),
        }
    }

    #[test]
    fn spec_carries_the_tenant_env_contract() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();

        assert_eq!(env["ROLE"], "tenant");
        // runuser lives in /usr/sbin; without PATH the guest bash tool can't
        // resolve it and every command ENOENTs.
        assert_eq!(
            env["PATH"],
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        );
        assert_eq!(env["SATURN_SESSION__SECRET"], "aa".repeat(32));
        assert_eq!(env["SATURN_CREDENTIALS__KEY"], "bb".repeat(32));
        // DBs must live in the root-only /data/state dir, not the volume root —
        // that 0700 dir is what keeps the agent user from reading them.
        assert_eq!(env["SATURN_DATABASE__PATH"], "/data/state/saturn.db");
        assert_eq!(env["VIZ_DB_PATH"], "/data/state/viz.db");
        // Uploads + workspace stay agent-owned under the volume root.
        assert_eq!(env["SATURN_UPLOADS__DIR"], "/data/uploads");
        // Skills on the volume — a rootfs-relative dir is wiped on image update.
        assert_eq!(env["SATURN_SKILLS__DIR"], "/data/skills");
        assert_eq!(env["SATURN_WORKSPACE__ROOT"], "/data/workspace");
        // Bash tool cwd is part of the reference-launcher env contract — keep it.
        assert_eq!(env["SATURN_TOOLS__BASH__WORKING_DIR"], "/data/workspace");
        // Durable runtime logs on the persistent volume, root-only dir.
        assert_eq!(env["SATURN_LOGGING__DIR"], "/data/state/logs");
        // RUST_LOG rides along only when the host sets it.
        assert!(!env.contains_key("RUST_LOG"));
    }

    #[test]
    fn configured_public_url_uses_the_sealed_core_boot_carrier_only() {
        for target in ["linux", "macos"] {
            let plain =
                build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), target);
            assert!(!plain
                .env
                .iter()
                .any(|(key, _)| key == "SATURN_API__EXTERNAL_BASE_URL"));
            let cfg = Config {
                external_base_url: Some("https://saturn.example.com".into()),
                ..test_cfg()
            };
            let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), target);
            assert_eq!(
                spec.env
                    .iter()
                    .filter(|(key, _)| key == "SATURN_API__EXTERNAL_BASE_URL")
                    .count(),
                1
            );
            assert!(spec
                .env
                .iter()
                .any(|(key, value)| key == "SATURN_API__EXTERNAL_BASE_URL"
                    && value == "https://saturn.example.com"));
            let rendered = crate::bootenv::render_env_file(&spec.env).unwrap();
            assert!(rendered
                .contains("export SATURN_API__EXTERNAL_BASE_URL=https://saturn.example.com\n"));
            assert!(spec
                .entrypoint
                .iter()
                .all(|arg| !arg.contains("saturn.example.com")));
            assert_eq!(cfg.app_url(), "http://localhost:9000");
        }
    }

    #[test]
    fn spec_forwards_host_rust_log_when_set() {
        let cfg = Config {
            rust_log: Some("saturn=trace".into()),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["RUST_LOG"], "saturn=trace");
    }

    #[test]
    fn tail_lines_windows_from_the_end_in_order() {
        assert_eq!(tail_lines("a\nb\nc", 2), vec!["b", "c"]);
        assert_eq!(tail_lines("a\nb\nc", 9), vec!["a", "b", "c"]);
        assert!(tail_lines("", 5).is_empty());
    }

    #[test]
    fn rotate_prev_log_renames_and_tolerates_absence() {
        let dir = tmp_scratch();
        let log = dir.join("vm.log");
        rotate_prev_log(&log); // absent: best-effort no-op
        std::fs::write(&log, "boot one").unwrap();
        rotate_prev_log(&log);
        assert!(!log.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("vm.log.1")).unwrap(),
            "boot one"
        );
    }

    #[test]
    fn spec_injects_agent_cap_only_when_set() {
        // Unset: neither limits var — the image default stays in force.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert!(!spec.env.iter().any(|(k, _)| k.starts_with("SATURN_LIMITS")));

        let capped = Config {
            cap: Some(20),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&capped, &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["SATURN_LIMITS__MAX_PERSISTENT_AGENTS"], "20");
        assert!(!env.contains_key("SATURN_LIMITS__ENABLED"));

        // 0 = uncapped: enforcement off entirely, no count override.
        let uncapped = Config {
            cap: Some(0),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&uncapped, &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["SATURN_LIMITS__ENABLED"], "false");
        assert!(!env.contains_key("SATURN_LIMITS__MAX_PERSISTENT_AGENTS"));
    }

    #[test]
    fn spec_injects_tool_rounds_only_when_set() {
        // Unset: no override — the image default stays in force.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert!(!spec
            .env
            .iter()
            .any(|(k, _)| k == "SATURN_TOOLS__MAX_TOOL_ROUNDS"));

        let cfg = Config {
            tool_rounds: Some(250),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["SATURN_TOOLS__MAX_TOOL_ROUNDS"], "250");
    }

    #[test]
    fn spec_injects_max_concurrent_only_when_set() {
        // Unset: no override — the image default stays in force.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert!(!spec
            .env
            .iter()
            .any(|(k, _)| k == "SATURN_DISPATCHER__MAX_CONCURRENT"));

        let cfg = Config {
            max_concurrent: Some(10),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(env["SATURN_DISPATCHER__MAX_CONCURRENT"], "10");
    }

    #[test]
    fn spec_maps_host_port_to_guest_8080() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps[0],
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 9000,
                guest: 8080
            }
        );
    }

    #[test]
    fn codex_sign_in_adds_the_registered_callback_forward_and_env() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 1455,
                    guest: 1455
                },
            ]
        );
        assert!(spec
            .env
            .iter()
            .any(|(k, v)| k == "SATURN_SELFHOST__CODEX_OAUTH" && v == "true"));
    }

    /// The Codex callback forward is fixed by OpenAI's client registration to
    /// `localhost:1455` — it must never follow a non-loopback app bind.
    #[test]
    fn codex_forward_stays_loopback_when_app_bind_is_unspecified() {
        let cfg = Config {
            bind: Ipv4Addr::UNSPECIFIED,
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![
                PortMap {
                    bind: Ipv4Addr::UNSPECIFIED,
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 1455,
                    guest: 1455
                },
            ]
        );
    }

    /// `bind` isn't persisted, so a later bare command always defaults back to
    /// loopback — the loopback forward must stay up under a non-loopback
    /// `--bind`, or that later probe reads a live guest as down.
    #[test]
    fn non_loopback_bind_adds_a_forward_without_dropping_loopback() {
        let cfg = Config {
            bind: Ipv4Addr::new(192, 168, 1, 10),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::new(192, 168, 1, 10),
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 1455,
                    guest: 1455
                },
            ]
        );
    }

    /// `127.0.0.2` is loopback-range but not the exact address `status`/
    /// `precheck_up` probe — it needs its own forward alongside 127.0.0.1, and
    /// (being loopback) no exposure warning.
    #[test]
    fn other_loopback_bind_adds_a_forward_and_warns_not() {
        let cfg = Config {
            bind: Ipv4Addr::new(127, 0, 0, 2),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::new(127, 0, 0, 2),
                    host: 9000,
                    guest: 8080
                },
                PortMap {
                    bind: Ipv4Addr::LOCALHOST,
                    host: 1455,
                    guest: 1455
                },
            ]
        );
        assert!(bind_exposure_warning(cfg.bind, cfg.port).is_none());
    }

    /// Duplicate host ports make passt/gvproxy refuse to start, so the app
    /// port wins — and the flag must go with the forward, or the guest offers
    /// a sign-in whose callback lands on Caddy instead of the listener.
    #[test]
    fn serving_the_app_on_the_callback_port_disables_the_sign_in() {
        let cfg = Config {
            port: 1455,
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 1455,
                guest: 8080
            }]
        );
        assert!(!spec
            .env
            .iter()
            .any(|(k, _)| k == "SATURN_SELFHOST__CODEX_OAUTH"));
    }

    /// The forward and the runtime flag ship together: a guest that advertises
    /// the sign-in with no forward would hang the browser on the callback.
    #[test]
    fn codex_sign_in_off_drops_both_the_forward_and_the_env() {
        let cfg = Config {
            codex_oauth: false,
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert_eq!(
            spec.port_maps,
            vec![PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 9000,
                guest: 8080
            }]
        );
        assert!(!spec
            .env
            .iter()
            .any(|(k, _)| k == "SATURN_SELFHOST__CODEX_OAUTH"));
    }

    /// passt exits if it can't bind the forward, which would take the whole
    /// VM down — so a busy 1455 drops the feature rather than the boot.
    #[test]
    fn a_busy_callback_port_drops_the_sign_in() {
        assert!(!codex_survives_port_check(true, true));
        assert!(codex_survives_port_check(true, false));
        assert!(!codex_survives_port_check(false, false));
        // The feature being off must not depend on the port being free.
        assert!(!codex_survives_port_check(false, true));
    }

    /// Pins the wiring, not just the predicate: `build_vm_spec` is the only
    /// caller that consults the real port. Forwarding a busy one takes passt
    /// — and the whole VM — down at boot; never forwarding a free one ships
    /// the feature dead. Both halves in one test: they contend for 1455.
    #[test]
    fn build_vm_spec_forwards_1455_only_while_it_is_free() {
        let cfg = Config {
            codex_oauth: true,
            ..test_cfg()
        };
        let forwards = |spec: &VmSpec| {
            spec.port_maps.contains(&PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: CODEX_CALLBACK_PORT,
                guest: CODEX_CALLBACK_PORT,
            }) && spec
                .env
                .iter()
                .any(|(k, v)| k == "SATURN_SELFHOST__CODEX_OAUTH" && v == "true")
        };

        let held = std::net::TcpListener::bind(("127.0.0.1", CODEX_CALLBACK_PORT)).ok();
        assert!(
            !forwards(&build_vm_spec(&cfg, &fixed_secrets(), Path::new("/rootfs"))),
            "a held callback port must not be forwarded"
        );

        // Skip the positive half if the bind failed — something outside the
        // test holds 1455, so releasing it is not ours to do.
        if held.is_some() {
            drop(held);
            assert!(
                forwards(&build_vm_spec(&cfg, &fixed_secrets(), Path::new("/rootfs"))),
                "a free callback port must be forwarded, or the feature ships dead"
            );
        }
    }

    #[test]
    fn spec_wires_passt_sock_and_pidfile_from_config() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let NetSpec::Passt(passt) = &spec.net else {
            panic!("linux spec must use the passt backend");
        };
        assert_eq!(
            passt.sock,
            PathBuf::from("/nonexistent/run/saturn-selfhost/passt.sock")
        );
        assert_eq!(
            passt.pid_file,
            PathBuf::from("/nonexistent/run/saturn-selfhost/passt.pid")
        );
        // Not vm.log: libkrun truncates the console log at VM start, which
        // would wipe passt's startup lines from a shared file.
        assert_eq!(
            passt.log_file,
            PathBuf::from("/nonexistent/run/saturn-selfhost/passt.log")
        );
    }

    #[test]
    fn mac_spec_wires_gvproxy_backend_from_config() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
        let NetSpec::Gvproxy(gv) = &spec.net else {
            panic!("macos spec must use the gvproxy backend");
        };
        assert_eq!(
            gv.vfkit_sock,
            PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy-net.sock")
        );
        assert_eq!(
            gv.api_sock,
            PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy-api.sock")
        );
        assert_eq!(
            gv.config_file,
            PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.yaml")
        );
        assert_eq!(
            gv.pid_file,
            PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.pid")
        );
        // Not vm.log: libkrun truncates the console log at VM start, which
        // would wipe gvproxy's startup lines from a shared file.
        assert_eq!(
            gv.log_file,
            PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.log")
        );
    }

    #[test]
    fn init_script_resolvers_are_per_backend() {
        // Linux keeps the exact public-resolver seed; macOS leads with gvproxy's
        // gateway DNS. Both scripts stay clear of the other backend's subnet.
        let linux = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = linux.entrypoint.last().unwrap();
        assert!(script
            .contains("printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf; "));
        assert!(!script.contains("192.168.127"));

        let mac = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
        let script = mac.entrypoint.last().unwrap();
        assert!(script.contains("nameserver 192.168.127.1"));
        assert!(!script.contains("172.16.0"));
    }

    #[test]
    fn init_script_configures_netns_before_unmounting_boot_share() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = spec.entrypoint.last().unwrap();
        let source = script.find(". /run/saturn-boot/env.sh").unwrap();
        let netcfg = script.find("python3 /run/saturn-boot/netcfg.py").unwrap();
        let umount = script.find("umount /run/saturn-boot").unwrap();
        // netcfg runs while the boot share is still mounted (after sourcing env,
        // before the unmount) — best-effort, so it must never abort init.
        assert!(source < netcfg && netcfg < umount);
        let tail = &script[netcfg..umount];
        assert!(
            tail.contains("|| true"),
            "netcfg failure must not abort boot"
        );
    }

    #[test]
    fn resolve_passt_prefers_env_then_appdir_then_path() {
        // Explicit override wins verbatim.
        let p = resolve_passt(
            |k| (k == "SATURN_PASST").then(|| "/opt/passt".into()),
            None,
            |_| false,
        );
        assert_eq!(p, PathBuf::from("/opt/passt"));

        // AppDir bundle preferred when present.
        let p = resolve_passt(
            |k| (k == "APPDIR").then(|| "/mnt".into()),
            None,
            |p| p == Path::new("/mnt/usr/bin/passt"),
        );
        assert_eq!(p, PathBuf::from("/mnt/usr/bin/passt"));

        // Falls through to PATH.
        let p = resolve_passt(
            |k| (k == "PATH").then(|| "/usr/bin:/bin".into()),
            None,
            |p| p == Path::new("/usr/bin/passt"),
        );
        assert_eq!(p, PathBuf::from("/usr/bin/passt"));

        // Bare name when nothing resolves (preserves a plain not-found failure).
        assert_eq!(
            resolve_passt(|_| None, None, |_| false),
            PathBuf::from("passt")
        );
    }

    #[test]
    fn resolve_gvproxy_prefers_env_then_bundle_then_path() {
        // Explicit override wins verbatim.
        let p = resolve_gvproxy(
            |k| (k == "SATURN_GVPROXY").then(|| "/opt/gvproxy".into()),
            None,
            |_| false,
        );
        assert_eq!(p, PathBuf::from("/opt/gvproxy"));

        // Bundled copy at ../libexec (the real tarball / brew keg layout) —
        // preferred even when a sibling gvproxy also exists.
        let p = resolve_gvproxy(
            |_| None,
            Some(Path::new("/opt/saturn/bin")),
            |p| {
                p == Path::new("/opt/saturn/bin/../libexec/gvproxy")
                    || p == Path::new("/opt/saturn/bin/gvproxy")
            },
        );
        assert_eq!(p, PathBuf::from("/opt/saturn/bin/../libexec/gvproxy"));

        // Falls through to PATH.
        let p = resolve_gvproxy(
            |k| (k == "PATH").then(|| "/usr/local/bin:/bin".into()),
            None,
            |p| p == Path::new("/usr/local/bin/gvproxy"),
        );
        assert_eq!(p, PathBuf::from("/usr/local/bin/gvproxy"));

        // Bare name when nothing resolves (preserves a plain not-found failure).
        assert_eq!(
            resolve_gvproxy(|_| None, None, |_| false),
            PathBuf::from("gvproxy")
        );
    }

    #[test]
    fn net_backend_selects_by_target_os() {
        let cfg = test_cfg();
        assert!(matches!(build_net_spec(&cfg, "linux"), NetSpec::Passt(_)));
        assert!(matches!(build_net_spec(&cfg, "macos"), NetSpec::Gvproxy(_)));
    }

    #[test]
    fn data_is_a_block_disk_not_virtiofs() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        // /data must be a guest-owned block device (so the agent user can own
        // files rootless), not a virtiofs mount — no virtiofs mounts by default.
        assert!(spec.mounts.is_empty());
        let data = &spec.disks[0];
        assert_eq!(data.id, "data");
        assert_eq!(data.image, PathBuf::from("/home/u/.saturn/data.img"));
        assert_eq!(data.guest, PathBuf::from("/data"));
        assert!(!data.read_only);
    }

    #[test]
    fn init_script_mounts_data_disk_tmpfs_then_seeds_hosts_and_execs() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = spec.entrypoint.last().unwrap();
        // First disk is /dev/vda mounted at /data; /tmp is a tmpfs; both before
        // the hosts seed and the final exec, in that order.
        let mount_data = script.find("mount -t ext4 /dev/vda /data").unwrap();
        let tmpfs = script.find("mount -t tmpfs tmpfs /tmp").unwrap();
        let v4 = script.find("127.0.0.1 localhost").unwrap();
        let v6 = script.find("::1 localhost").unwrap();
        // The resolver seed is what lets the guest reach LLM/integration hosts;
        // it must land in /etc/resolv.conf before the entrypoint exec.
        let resolv = script
            .find("nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf")
            .unwrap();
        let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
        assert!(mount_data < exec && tmpfs < exec && v4 < exec && v6 < exec && resolv < exec);
        assert!(mount_data < v4, "mounts come before the hosts seed");
    }

    #[test]
    fn init_script_resyncs_clock_from_rtc_on_both_backends() {
        // Host sleep pauses the guest counter; the wall-clock drifts behind
        // until resynced from the PL031 RTC (live host time on every read).
        let linux = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = linux.entrypoint.last().unwrap();
        let sysfs = script.find("mount -t sysfs sysfs /sys").unwrap();
        let sync = script.find("R=/sys/class/rtc/rtc0/since_epoch").unwrap();
        let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
        assert!(sysfs < sync && sync < exec);
        // A failed sysfs mount or absent rtc node (x86/KVM) must never abort
        // boot: mount is || true, the sync is gated on node readability.
        assert!(script[sysfs..sync].contains("|| true"));
        assert!(script.contains("if [ -r $R ]; then date -u -s @$(cat $R)"));
        // One immediate sync, then a backgrounded 60s resync loop.
        assert!(script.contains("while :; do sleep 60; date -u -s @$(cat $R)"));
        assert!(script.contains("done & fi"));

        // macOS drives mounts through the raw-syscall helper (util-linux mount
        // is euid-rejected there); same gated sync rides after it.
        let mac = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
        let script = mac.entrypoint.last().unwrap();
        assert!(script.contains("m sysfs /sys sysfs 1"));
        assert!(script.contains("R=/sys/class/rtc/rtc0/since_epoch"));
    }

    fn workspace_mount(guest: &str, writable: bool) -> Mount {
        Mount {
            host: PathBuf::from("/home/u/project"),
            guest: PathBuf::from(guest),
            writable,
        }
    }

    #[test]
    fn spec_populates_mounts_from_config() {
        let m = workspace_mount("/data/workspace/project", true);
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![m.clone()]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        assert_eq!(spec.mounts, vec![m]);
        // /data stays a block disk regardless of extra virtio-fs shares.
        assert_eq!(spec.disks[0].guest, PathBuf::from("/data"));
    }

    #[test]
    fn no_mounts_omits_the_mounts_note_key() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert!(
            !spec
                .env
                .iter()
                .any(|(k, _)| k == "SATURN_WORKSPACE__MOUNTS_NOTE"),
            "no mounts => no note key => byte-identical prompt"
        );
    }

    #[test]
    fn mounts_note_lists_guest_paths_with_rw_ro_wording() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![
                workspace_mount("/data/workspace/pr80-share", true),
                workspace_mount("/data/workspace/docs", false),
            ]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        let note = &env["SATURN_WORKSPACE__MOUNTS_NOTE"];
        assert!(note.contains("/data/workspace/pr80-share (read-write)"));
        assert!(note.contains("/data/workspace/docs (read-only)"));
        assert!(note.contains("absolute paths"));
        // The composed note must survive the boot-env renderer's quoting rules.
        assert!(crate::bootenv::render_env_file(&spec.env).is_ok());
    }

    #[test]
    fn init_script_mounts_share_plain_then_idmapped_bind_before_exec() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        let data = script.find("mount -t ext4 /dev/vda /data").unwrap();
        let proc = script.find("mount -t proc proc /proc").unwrap();
        let share = script
            .find("mount -t virtiofs mnt0 '/data/workspace/project' 2>/dev/null")
            .unwrap();
        let bind = script
            .find(
                "mount --bind '/data/workspace/project' '/data/workspace/project' \
                 -o X-mount.idmap=b:0:1001:1",
            )
            .unwrap();
        let check = script
            .find("[ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ]")
            .unwrap();
        // The share's abort clause, not the boot preamble's earlier `|| exit 1`.
        let abort = check + script[check..].find("|| exit 1").unwrap();
        let tmpfs = script.find("mount -t tmpfs tmpfs /tmp").unwrap();
        let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
        // Plain mount before the idmapped bind (attach on a fresh superblock races
        // the async FUSE INIT), bind before the uid check, all before tmpfs + exec.
        assert!(data < proc && proc < share, "proc mount precedes the share");
        assert!(share < bind && bind < check && check < abort);
        assert!(tmpfs < data && abort < exec);
        // The inverted idmap direction (EOVERFLOW) must never be emitted.
        assert!(!script.contains("b:1001:0:1"));
    }

    #[test]
    fn init_script_share_falls_back_to_read_only_when_idmap_fails() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        // A failed bind or a root uid that doesn't remap falls back to a visible
        // read-only share; the double umount clears the possibly-stacked pair.
        // Only a wholly-unmountable share aborts init.
        assert!(script.contains(
            "mount -t virtiofs mnt0 '/data/workspace/project' 2>/dev/null \
             && mount --bind '/data/workspace/project' '/data/workspace/project' \
             -o X-mount.idmap=b:0:1001:1 2>/dev/null \
             && [ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ] \
             || { umount '/data/workspace/project' 2>/dev/null; \
             umount '/data/workspace/project' 2>/dev/null; \
             mount -t virtiofs mnt0 '/data/workspace/project' -o ro; } || exit 1"
        ));
    }

    #[test]
    fn init_script_writable_share_verifies_idmap_root_uid() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        // An attach that silently doesn't take leaves a mounted-but-unwritable rw
        // share; the root-uid check turns that into a visible read-only fallback.
        assert!(script.contains("[ x$(stat -c %u '/data/workspace/project' 2>/dev/null) = x1001 ]"));
    }

    #[test]
    fn init_script_ro_share_mounts_ro_then_best_effort_idmap_bind() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount("/data/workspace/docs", false)]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        assert!(script.contains(
            "mount -t virtiofs mnt0 '/data/workspace/docs' -o ro || exit 1; \
             mount --bind '/data/workspace/docs' '/data/workspace/docs' \
             -o ro,X-mount.idmap=b:0:1001:1 2>/dev/null || true"
        ));
    }

    #[test]
    fn init_script_contains_no_double_quotes() {
        // libkrun ships argv via the kernel cmdline wrapped in unescaped quotes;
        // an embedded `"` re-splits argv and truncates the init script.
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![
                workspace_mount("/data/workspace/project", true),
                workspace_mount("/data/workspace/docs", false),
            ]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        assert!(!spec.entrypoint.last().unwrap().contains('"'));
    }

    #[test]
    fn every_spec_env_value_renders_shell_safe() {
        // The real env (ROLE, hex secrets, /data/state paths) must all pass the
        // boot-file renderer — no value needs quoting, so the sourced file is safe.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        assert!(crate::bootenv::render_env_file(&spec.env).is_ok());
    }

    #[test]
    fn linux_carries_a_readonly_boot_share_at_the_boot_dir() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let BootEnv::Share(share) = &spec.boot_env else {
            panic!("linux must deliver the boot env over a virtio-fs share");
        };
        assert_eq!(
            share.host,
            PathBuf::from("/nonexistent/run/saturn-selfhost/boot")
        );
        assert_eq!(share.guest, PathBuf::from("/run/saturn-boot"));
        assert!(!share.writable, "boot share must be read-only");
        // Linux must NOT emit the macOS syscall-mount helpers or drive mounts
        // through them — it uses the util-linux `mount` command.
        let script = spec.entrypoint.last().unwrap();
        assert!(!script.contains("m(){"), "no syscall mounter on linux");
        assert!(!script.contains("um "), "no syscall umount on linux");
    }

    #[test]
    fn scrub_boot_secrets_removes_env_and_block_image() {
        // Both plaintext carriers must be gone after scrub, on every up() exit.
        let dir = tmp_scratch();
        let boot = dir.join("boot");
        crate::bootenv::stage(&boot, &[("SATURN_SESSION__SECRET".into(), "a".repeat(64))]).unwrap();
        let image = dir.join("bootenv.img");
        fs::write(&image, b"secret ext4 bytes").unwrap();
        assert!(boot.join("env.sh").exists() && image.exists());
        scrub_boot_secrets(&boot, &image);
        assert!(!boot.join("env.sh").exists(), "staged env must be removed");
        assert!(!image.exists(), "block image must be removed");
        // Idempotent: a Linux run has no image, so a second call must not error.
        scrub_boot_secrets(&boot, &image);
    }

    #[test]
    fn macos_carries_the_boot_env_as_a_readonly_block_image() {
        // HVF attaches only the root virtio-fs tag, so macOS delivers the env over
        // a virtio-block image the guest mounts by device node.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
        let BootEnv::Block(disk) = &spec.boot_env else {
            panic!("macos must deliver the boot env over a block image");
        };
        assert_eq!(disk.guest, PathBuf::from("/run/saturn-boot"));
        assert!(disk.read_only, "boot-env image must be read-only");
        assert_eq!(
            disk.image,
            PathBuf::from("/nonexistent/run/saturn-selfhost/bootenv.img")
        );
        // The block boot-env is added after the data disks, so its guest node is
        // the next letter; macOS mounts it through the syscall helper (util-linux
        // `mount` is rejected there), read-only (MS_RDONLY flag 1).
        let script = spec.entrypoint.last().unwrap();
        assert!(
            script.contains("m(){"),
            "macos must define the syscall mounter"
        );
        assert!(script.contains("m /dev/vdb /run/saturn-boot ext4 1 || exit 1"));
        assert!(
            script.contains("m /dev/vda /data ext4 0"),
            "data via the helper"
        );
        assert!(
            !script.contains("mount -t virtiofs bootenv"),
            "macos must not use a virtio-fs boot share"
        );
        assert!(
            !script.contains('"'),
            "no double-quote may reach the guest kernel cmdline"
        );
    }

    #[test]
    fn macos_rejects_mounts_but_linux_and_empty_are_allowed() {
        let mounts = vec![workspace_mount("/data/workspace/p", true)];
        assert!(reject_unsupported_mounts("macos", &mounts).is_err());
        assert!(reject_unsupported_mounts("macos", &[]).is_ok());
        assert!(reject_unsupported_mounts("linux", &mounts).is_ok());
    }

    #[test]
    fn init_script_sources_then_umounts_boot_env_before_any_work() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount("/data/workspace/project", true)]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        let mount_boot = script
            .find("mount -t virtiofs bootenv /run/saturn-boot -o ro || exit 1")
            .unwrap();
        let source = script.find(". /run/saturn-boot/env.sh || exit 1").unwrap();
        let umount = script.find("umount /run/saturn-boot").unwrap();
        let mount_data = script.find("mount -t ext4 /dev/vda /data").unwrap();
        let share = script.find("mount -t virtiofs mnt0").unwrap();
        let exec = script.find("exec /usr/local/bin/entrypoint.sh").unwrap();
        // mount → source → umount, and all of it before /data, the user share,
        // and the entrypoint exec — the secret file is gone before Saturn starts.
        assert!(mount_boot < source && source < umount);
        assert!(umount < mount_data && mount_data < share && share < exec);
    }

    #[test]
    fn init_script_has_no_secret_material() {
        // The init script IS the sole cmdline argv; no secret value may appear in
        // it (they ride the sourced boot file, never the world-readable cmdline).
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = spec.entrypoint.last().unwrap();
        assert!(!script.contains(&"aa".repeat(32)), "session secret leaked");
        assert!(!script.contains(&"bb".repeat(32)), "credentials key leaked");
        assert!(!script.contains("SATURN_SESSION__SECRET"));
        assert!(!script.contains("SATURN_CREDENTIALS__KEY"));
    }

    #[test]
    fn no_argv_entry_carries_secret_material() {
        // Belt-and-suspenders over the whole argv (what libkrun serializes onto
        // the guest kernel cmdline): grep every entry for the secret values.
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        for arg in &spec.entrypoint {
            assert!(!arg.contains(&"aa".repeat(32)));
            assert!(!arg.contains(&"bb".repeat(32)));
        }
    }

    #[test]
    fn cmdline_budget_accepts_a_two_mount_spec() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![
                workspace_mount("/data/workspace/project", true),
                workspace_mount("/data/workspace/docs", false),
            ]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        check_cmdline_budget(&spec).unwrap();
    }

    #[test]
    fn cmdline_budget_rejects_an_oversized_mount_set() {
        // The kernel silently truncates an overlong cmdline and the guest init
        // never runs — the guard must fail loud before boot instead.
        let long = "x".repeat(48);
        let mounts = (0..6)
            .map(|n| workspace_mount(&format!("/data/workspace/{long}-{n}"), true))
            .collect();
        let spec = build_vm_spec_for(
            &cfg_with_mounts(mounts),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let err = check_cmdline_budget(&spec).unwrap_err();
        assert!(err.to_string().contains("--mount"));
    }

    #[test]
    fn init_script_tags_shares_in_add_order() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![
                workspace_mount("/data/workspace/a", true),
                workspace_mount("/data/workspace/b", true),
            ]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        let m0 = script.find("mnt0 '/data/workspace/a'").unwrap();
        let m1 = script.find("mnt1 '/data/workspace/b'").unwrap();
        assert!(m0 < m1, "tag order must match libkrun add order");
    }

    #[test]
    fn init_script_has_no_user_share_lines_without_mounts() {
        let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
        let script = spec.entrypoint.last().unwrap();
        // The bootenv share is always present; only user shares (mnt*/proc) are
        // absent with no --mount.
        assert!(!script.contains("mnt0"));
        assert!(!script.contains("mount -t proc"));
    }

    #[test]
    fn hostile_guest_path_is_quoted_not_executed() {
        let spec = build_vm_spec_for(
            &cfg_with_mounts(vec![workspace_mount(
                "/data/workspace/x;touch /pwned",
                true,
            )]),
            &fixed_secrets(),
            Path::new("/rootfs"),
            "linux",
        );
        let script = spec.entrypoint.last().unwrap();
        // The metacharacters survive only inside single quotes — never as a command.
        assert!(script.contains("'/data/workspace/x;touch /pwned'"));
        assert!(!script.contains("; touch /pwned"));
    }

    #[test]
    fn mount_warning_states_write_access() {
        let w = mount_warning(&workspace_mount("/data/workspace/p", true));
        assert!(w.contains("read AND WRITE") && w.contains("/home/u/project"));
        let ro = mount_warning(&workspace_mount("/data/workspace/p", false));
        assert!(ro.contains("read ") && !ro.contains("WRITE"));
    }

    #[test]
    fn bind_exposure_warning_fires_only_off_loopback() {
        assert!(bind_exposure_warning(Ipv4Addr::LOCALHOST, 8080).is_none());
        let w = bind_exposure_warning(Ipv4Addr::UNSPECIFIED, 8080).unwrap();
        assert!(w.contains("--bind 0.0.0.0"));
        assert!(w.contains("every interface"));
        assert!(w.contains(":8080"));
        assert!(w.contains("no authentication"));
        let w = bind_exposure_warning(Ipv4Addr::new(100, 64, 0, 5), 9000).unwrap();
        assert!(w.contains("http://100.64.0.5:9000"));
        assert!(w.contains("no authentication"));
    }

    #[test]
    fn test_cfg_run_dir_is_hermetic() {
        // precheck's is_running probes run_dir's pidfile; a real path lets a
        // live VM on the host machine leak into the suite.
        assert!(!test_cfg().run_dir.exists());
    }

    #[test]
    fn precheck_refuses_a_held_port_and_names_the_loopback_shadow() {
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = Config { port, ..test_cfg() };
        let err = precheck_up(&cfg).unwrap_err().to_string();
        // The message must name the host-loopback shadow, not just "in use", so the
        // fix (stop the dev stack / rebind) is actionable.
        assert!(err.contains("host-loopback"), "message: {err}");
        assert!(err.contains("--port"));
    }

    /// A bind address the host doesn't have (typo, or a tailnet IP before the
    /// interface is up) must not be reported as "already held" — that names
    /// the wrong remedy (stopping a process instead of fixing the address).
    #[test]
    fn precheck_probes_every_forward_plus_loopback_for_a_wildcard_bind() {
        let mut cfg = test_cfg();
        assert_eq!(precheck_probe_addrs(&cfg), vec![Ipv4Addr::LOCALHOST]);
        cfg.bind = Ipv4Addr::UNSPECIFIED;
        assert_eq!(
            precheck_probe_addrs(&cfg),
            vec![Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST]
        );
        cfg.bind = Ipv4Addr::new(100, 64, 0, 5);
        assert_eq!(
            precheck_probe_addrs(&cfg),
            vec![Ipv4Addr::LOCALHOST, Ipv4Addr::new(100, 64, 0, 5)]
        );
    }
    #[test]
    fn precheck_reports_an_unassignable_bind_distinctly_from_busy() {
        // Port 0: the OS always has a free ephemeral port, so the loopback leg
        // of the probe passes without binding-then-dropping a fixed port a
        // parallel test could grab in between. `bind()` rejects TEST-NET-1
        // (never assigned to a real interface) on the address, before port
        // allocation, so this is deterministic even at port 0.
        let cfg = Config {
            port: 0,
            bind: Ipv4Addr::new(192, 0, 2, 1), // TEST-NET-1: never assigned
            ..test_cfg()
        };
        let err = precheck_up(&cfg).unwrap_err().to_string();
        assert!(err.contains("not assigned to this host"), "message: {err}");
        assert!(err.contains("SATURN_BIND"));
        assert!(!err.contains("already held"));
    }

    #[test]
    fn status_labels_map_running_and_health() {
        assert_eq!(running_label(true), "running");
        assert_eq!(running_label(false), "not running");
        assert_eq!(health_label(true), "healthy");
        assert_eq!(health_label(false), "unreachable");
    }

    #[test]
    fn image_version_extracts_tag_not_port() {
        assert_eq!(
            image_version("ghcr.io/zer0dot/saturn-tenant:latest"),
            "latest"
        );
        assert_eq!(
            image_version("ghcr.io/zer0dot/saturn-tenant:v1.2.3"),
            "v1.2.3"
        );
        // A registry host:port with no tag must not report the port as a version.
        assert_eq!(
            image_version("localhost:5000/saturn-tenant"),
            "localhost:5000/saturn-tenant"
        );
        // Untagged → whole ref.
        assert_eq!(image_version("saturn-tenant"), "saturn-tenant");
        // A digest-pinned ref has no tag; report the whole ref, never the digest
        // hex (which `rsplit_once(':')` would otherwise surface as a "version").
        assert_eq!(
            image_version("ghcr.io/zer0dot/saturn-tenant@sha256:abc123"),
            "ghcr.io/zer0dot/saturn-tenant@sha256:abc123"
        );
        assert_eq!(
            image_version("localhost:5000/saturn-tenant@sha256:abc123"),
            "localhost:5000/saturn-tenant@sha256:abc123"
        );
    }

    #[test]
    fn recorded_version_beats_the_tag_proxy_in_status() {
        let dir = tmp_scratch();
        let mut cfg = test_cfg();
        cfg.image_dir = dir.join("rootfs");
        cfg.image = "ghcr.io/zer0dot/saturn-tenant:latest".into();
        // No record yet → the tag proxy.
        assert_eq!(status_version(&cfg), "latest");
        std::fs::write(cfg.image_version_file(), "0.3.1\n").unwrap();
        assert_eq!(status_version(&cfg), "0.3.1");
        // A blank record reads as absent, not as an empty version.
        std::fs::write(cfg.image_version_file(), "  \n").unwrap();
        assert_eq!(status_version(&cfg), "latest");
    }

    #[test]
    fn selfupdate_summary_covers_every_outcome_and_stays_nonfatal() {
        use crate::selfupdate::Outcome;
        let s = selfupdate_summary(&Ok(Outcome::Updated {
            from: "0.2.15".into(),
            to: "0.2.18".into(),
        }));
        assert_eq!(
            s,
            "launcher updated 0.2.15 → 0.2.18 (takes effect on the next saturn command)"
        );
        let s = selfupdate_summary(&Ok(Outcome::UpToDate {
            version: "0.2.18".into(),
        }));
        assert_eq!(s, "launcher 0.2.18 is current");
        assert!(selfupdate_summary(&Ok(Outcome::Brew)).contains("brew upgrade saturn"));
        let s = selfupdate_summary(&Ok(Outcome::ExtractAndRun));
        assert!(s.contains("extracted AppImage"));
        assert!(s.contains("install.sh"), "remedy must match the Err arm's");
        assert!(selfupdate_summary(&Ok(Outcome::Unmanaged)).contains("not a release install"));
        assert!(selfupdate_summary(&Ok(Outcome::UnsupportedPlatform)).contains("no launcher"));
        let s = selfupdate_summary(&Err(anyhow::anyhow!("dns broke")));
        assert!(s.starts_with("warning:"), "{s}");
        assert!(s.contains("dns broke"));
        assert!(s.contains("install.sh"));
    }

    #[test]
    fn update_bails_while_the_vm_is_running() {
        let dir = tmp_scratch();
        let mut cfg = test_cfg();
        cfg.run_dir = dir.clone();
        // This test's own pid is provably alive; 0 start-time skips the
        // recycled-pid check.
        std::fs::write(dir.join("vm.pid"), format!("{} 0", std::process::id())).unwrap();
        let err = update(&cfg).unwrap_err();
        assert!(err.to_string().contains("saturn down"), "{err}");
    }

    #[test]
    fn update_flow_runs_selfupdate_despite_pull_failure_and_propagates_it() {
        use std::cell::Cell;
        let ran = Cell::new(false);
        let (line, warn, out) = update_flow(Err(anyhow::anyhow!("registry down")), || {
            ran.set(true);
            Ok(crate::selfupdate::Outcome::UpToDate {
                version: "0.2.18".into(),
            })
        });
        assert!(ran.get(), "self-update must run even when the pull failed");
        assert!(!warn);
        assert_eq!(line, "launcher 0.2.18 is current");
        assert!(out.is_err(), "the pull error must still fail the command");
    }

    #[test]
    fn update_flow_warns_on_selfupdate_failure_without_failing() {
        let (line, warn, out) = update_flow(Ok("0.2.18".into()), || Err(anyhow::anyhow!("boom")));
        assert!(warn);
        assert!(line.starts_with("warning:"));
        assert!(out.is_ok(), "a self-update failure must not fail `update`");
    }

    #[test]
    fn launcher_line_matches_the_smoke_grep_shape() {
        let line = launcher_line();
        assert!(line.starts_with("launcher : "), "{line}");
        assert_eq!(line, format!("launcher : {}", env!("SATURN_VERSION")));
    }

    #[test]
    fn skew_line_gates_on_release_install() {
        assert!(skew_line(true, "0.2.15", Some("0.2.18")).is_some());
        assert!(skew_line(false, "0.2.15", Some("0.2.18")).is_none());
        assert!(skew_line(true, "0.2.15", None).is_none());
    }

    #[test]
    fn full_version_report_carries_launcher_and_image_lines() {
        let dir = tmp_scratch();
        let mut cfg = test_cfg();
        cfg.image_dir = dir.join("rootfs");
        let report = full_version_report(&cfg);
        let mut lines = report.lines();
        assert!(lines.next().unwrap().starts_with("saturn-selfhost "));
        assert!(lines.next().unwrap().starts_with("saturn image "));
        assert!(lines.next().is_none());
    }

    #[test]
    fn version_skew_warns_only_when_launcher_is_older() {
        assert!(version_skew_warning("0.2.15", "0.2.18").is_some());
        assert!(version_skew_warning("0.2.18", "0.2.18").is_none());
        assert!(version_skew_warning("0.3.0", "0.2.18").is_none());
        // Unparseable versions (dev builds, unrecorded images) never warn.
        assert!(version_skew_warning("dev", "0.2.18").is_none());
        assert!(version_skew_warning("0.2.15", "unknown").is_none());
    }

    #[test]
    fn image_version_report_distinguishes_recorded_unrecorded_and_missing() {
        let dir = tmp_scratch();
        let mut cfg = test_cfg();
        cfg.image_dir = dir.join("rootfs");
        // Nothing pulled yet.
        assert_eq!(
            image_version_report(&cfg),
            "saturn image none (run 'saturn up' to pull one)"
        );
        // A rootfs without a record: pulled by a launcher predating recording.
        std::fs::create_dir_all(cfg.image_dir.join("etc")).unwrap();
        assert_eq!(
            image_version_report(&cfg),
            "saturn image unknown (pulled by an older launcher; run 'saturn update')"
        );
        std::fs::write(cfg.image_version_file(), "0.2.0\n").unwrap();
        assert_eq!(image_version_report(&cfg), "saturn image 0.2.0");
    }

    #[test]
    fn nuke_refuses_root_relative_or_home() {
        let home = Path::new("/home/u");
        assert!(is_dangerous_data_dir(Path::new("/"), Some(home)).unwrap());
        assert!(is_dangerous_data_dir(Path::new("relative/dir"), Some(home)).unwrap());
        assert!(is_dangerous_data_dir(home, Some(home)).unwrap());
        // The real default is safe.
        assert!(!is_dangerous_data_dir(Path::new("/home/u/.saturn"), Some(home)).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn desloppify_i_home_aliases_fail_before_shutdown_or_secret_removal() {
        use std::cell::Cell;
        use std::os::unix::fs::symlink;

        let temporary = tmp_scratch();
        let home = temporary.join("home");
        fs::create_dir_all(home.join("child")).unwrap();
        fs::write(home.join("keep"), b"persistent home bytes").unwrap();
        let alias = temporary.join("alias");
        symlink(home.join("child"), &alias).unwrap();
        let mut cfg = test_cfg();
        cfg.secrets_file = temporary.join("secrets.env");
        cfg.run_dir = temporary.join("run");
        fs::create_dir_all(cfg.boot_dir()).unwrap();
        fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
        fs::write(cfg.boot_dir().join("env.sh"), b"synthetic boot secret").unwrap();
        fs::write(cfg.boot_env_image(), b"synthetic boot image").unwrap();
        for data_dir in [home.join("child/.."), alias.join(".."), home.join(".")] {
            cfg.data_dir = data_dir;
            let stopped = Cell::new(false);
            let result = nuke_with_shutdown(&cfg, Some(&home), || {
                stopped.set(true);
                Ok(())
            });
            assert!(result.is_err(), "accepted {}", cfg.data_dir.display());
            assert!(!stopped.get());
            assert_eq!(
                fs::read(&cfg.secrets_file).unwrap(),
                b"synthetic stored secret"
            );
            assert_eq!(
                fs::read(cfg.boot_dir().join("env.sh")).unwrap(),
                b"synthetic boot secret"
            );
            assert_eq!(
                fs::read(cfg.boot_env_image()).unwrap(),
                b"synthetic boot image"
            );
            assert_eq!(
                fs::read(home.join("keep")).unwrap(),
                b"persistent home bytes"
            );
        }
        fs::remove_dir_all(temporary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn desloppify_i_root_aliases_are_checked_without_deleting_them() {
        let temporary = tmp_scratch();
        let alias = temporary.join("root");
        std::os::unix::fs::symlink("/", &alias).unwrap();
        assert!(is_dangerous_data_dir(&alias.join("."), None).unwrap());
        assert!(is_dangerous_data_dir(&alias.join(".."), None).unwrap());
        assert!(!is_dangerous_data_dir(&alias, None).unwrap());
        fs::remove_file(alias).unwrap();
        fs::remove_dir(temporary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn desloppify_i_final_symlink_is_removed_without_deleting_its_target() {
        use std::cell::Cell;

        let temporary = tmp_scratch();
        let home = temporary.join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join("keep"), b"persistent home bytes").unwrap();
        let mut cfg = test_cfg();
        cfg.data_dir = temporary.join("data-link");
        cfg.secrets_file = temporary.join("secrets.env");
        cfg.run_dir = temporary.join("run");
        std::os::unix::fs::symlink(&home, &cfg.data_dir).unwrap();
        fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
        let stopped = Cell::new(false);
        nuke_with_shutdown(&cfg, Some(&home), || {
            assert!(cfg
                .data_dir
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(cfg.secrets_file.exists());
            stopped.set(true);
            Ok(())
        })
        .unwrap();
        assert!(stopped.get());
        assert!(fs::symlink_metadata(&cfg.data_dir).is_err());
        assert!(!cfg.secrets_file.exists());
        assert_eq!(
            fs::read(home.join("keep")).unwrap(),
            b"persistent home bytes"
        );
        let parent_alias = temporary.join("home-alias");
        std::os::unix::fs::symlink(&home, &parent_alias).unwrap();
        cfg.data_dir = parent_alias.join(".saturn");
        fs::create_dir(&cfg.data_dir).unwrap();
        fs::write(cfg.data_dir.join("data"), b"disposable state").unwrap();
        nuke_with_shutdown(&cfg, Some(&home), || Ok(())).unwrap();
        assert!(!home.join(".saturn").exists());
        assert_eq!(
            fs::read(home.join("keep")).unwrap(),
            b"persistent home bytes"
        );
        fs::remove_dir_all(temporary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn desloppify_i_unresolvable_traversal_fails_before_shutdown() {
        let temporary = tmp_scratch();
        let alias = temporary.join("loop");
        std::os::unix::fs::symlink(&alias, &alias).unwrap();
        let mut cfg = test_cfg();
        cfg.data_dir = alias.join("data");
        cfg.secrets_file = temporary.join("secrets.env");
        cfg.run_dir = temporary.join("run");
        fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
        assert!(nuke_with_shutdown(&cfg, None, || panic!("shutdown before preflight")).is_err());
        assert_eq!(
            fs::read(&cfg.secrets_file).unwrap(),
            b"synthetic stored secret"
        );
        fs::remove_file(alias).unwrap();
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn boot_env_is_cleaned_only_after_health_resolves() {
        use std::cell::RefCell;
        // Records the order of "health" vs "cleanup"; the guest sources env.sh
        // during boot, so cleanup must never precede the health probe.
        let events: RefCell<Vec<&str>> = RefCell::new(Vec::new());
        let healthy = await_health_then_cleanup(
            Path::new("/run/boot"),
            || {
                events.borrow_mut().push("health");
                true
            },
            |_| events.borrow_mut().push("cleanup"),
        );
        assert!(healthy);
        assert_eq!(*events.borrow(), ["health", "cleanup"]);
    }

    #[test]
    fn boot_env_is_cleaned_even_when_health_times_out() {
        use std::cell::Cell;
        let cleaned = Cell::new(false);
        let healthy =
            await_health_then_cleanup(Path::new("/run/boot"), || false, |_| cleaned.set(true));
        assert!(!healthy, "timeout path must report unhealthy");
        assert!(
            cleaned.get(),
            "secrets must be dropped on the timeout path too"
        );
    }
}
