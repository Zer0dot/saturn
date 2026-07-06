//! Command handlers. Thin glue over [`crate::config`], [`crate::secrets`],
//! [`crate::image`], [`crate::health`], and [`crate::runtime`]: resolve config,
//! mint secrets, pull the image, boot, and poll for health. The actual
//! hypervisor boot lives behind the `libkrun` feature (default builds report
//! that they have no backend).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::config::{Config, VM_NAME};
use crate::health;
use crate::runtime::{Disk, KvmRuntime, Runtime, VmSpec};
use crate::secrets::Secrets;

/// Guest port Caddy listens on inside the tenant image.
const GUEST_PORT: u16 = 8080;

/// Assemble the full boot spec from config + secrets + the unpacked rootfs.
///
/// The env list and entrypoint are the load-bearing contract with the tenant
/// image: `ROLE=tenant` selects the supervisor path, the DB paths point into the
/// root-only `/data/state` dir (agent-unreadable). `/data` is a guest-owned ext4
/// block device (so the `agent` user can own files rootless); the entrypoint
/// mounts it, makes `/tmp` a tmpfs (agent-writable without touching the read-only
/// virtiofs rootfs), and seeds `localhost` into `/etc/hosts` (the guest has none)
/// before exec-ing the image entrypoint. A single `/bin/sh -c` string because
/// libkrun rejects multi-line argv.
pub(crate) fn build_vm_spec(cfg: &Config, secrets: &Secrets, rootfs: &Path) -> VmSpec {
    let mut env: Vec<(String, String)> = vec![("ROLE".into(), "tenant".into())];
    for (k, v) in secrets.as_env() {
        env.push((k.to_string(), v.to_string()));
    }
    for (k, v) in [
        ("SATURN_DATABASE__PATH", "/data/state/saturn.db"),
        ("VIZ_DB_PATH", "/data/state/viz.db"),
        ("SATURN_UPLOADS__DIR", "/data/uploads"),
        ("SATURN_WORKSPACE__ROOT", "/data/workspace"),
        ("SATURN_TOOLS__BASH__WORKING_DIR", "/data/workspace"),
    ] {
        env.push((k.to_string(), v.to_string()));
    }

    let disks = vec![Disk {
        id: "data".into(),
        image: cfg.data_image(),
        guest: PathBuf::from("/data"),
        read_only: false,
    }];

    VmSpec {
        name: VM_NAME.to_string(),
        rootfs: rootfs.to_path_buf(),
        cpus: cfg.cpus,
        mem_mib: cfg.mem_mib,
        port_map: (cfg.port, GUEST_PORT),
        mounts: vec![], // local-workspace virtiofs mounts append here later
        entrypoint: vec!["/bin/sh".into(), "-c".into(), guest_init_script(&disks)],
        disks,
        env,
    }
}

/// The guest's `/bin/sh -c` line: mount each block disk at its guest path (first
/// disk = `/dev/vda`, in add order), give `/tmp` a tmpfs, seed `/etc/hosts`, then
/// exec the image entrypoint.
fn guest_init_script(disks: &[Disk]) -> String {
    let mut s = String::new();
    for (i, disk) in disks.iter().enumerate() {
        let dev = format!("/dev/vd{}", (b'a' + i as u8) as char);
        let guest = disk.guest.display();
        s.push_str(&format!("mkdir -p {guest}; mount {dev} {guest}; "));
    }
    s.push_str("mount -t tmpfs tmpfs /tmp; ");
    s.push_str("echo 127.0.0.1 localhost >> /etc/hosts; ");
    s.push_str("echo ::1 localhost >> /etc/hosts; ");
    // The image ships no resolver; seed public nameservers so the guest can
    // resolve LLM/integration hosts. libkrun's TSI proxies the guest's outbound
    // through the host, so any host-reachable resolver works.
    s.push_str("printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf; ");
    s.push_str("exec /usr/local/bin/entrypoint.sh");
    s
}

/// Boot health-poll budget. Cold boot + Saturn migrations + Caddy can take a
/// while on first run; the reference script waits ~180s (90 × 2s).
const HEALTH_TIMEOUT: Duration = Duration::from_secs(180);
const HEALTH_INTERVAL: Duration = Duration::from_secs(2);

/// Outcome of [`precheck_up`]: whether a boot should proceed.
pub enum Precheck {
    Proceed,
    AlreadyRunning,
}

/// Fast pre-boot gate. Run before the browser fork so we never strand a detached
/// health-poller for a boot that won't happen (busy port, or already up).
pub fn precheck_up(cfg: &Config) -> Result<Precheck> {
    let rt = KvmRuntime::new(cfg.pid_file(), cfg.log_file());
    if rt.is_running() {
        println!("already running → http://localhost:{}", cfg.port);
        return Ok(Precheck::AlreadyRunning);
    }
    // Fail fast on a busy port (a stray `dx serve`) before the expensive pull —
    // booting onto a taken port would just hang the health wait.
    if health::port_in_use(cfg.port) {
        anyhow::bail!(
            "port {} is in use — stop what's holding it or pass --port <free port>",
            cfg.port
        );
    }
    Ok(Precheck::Proceed)
}

/// Pull (if needed), boot the microVM, wait for health, print the URL.
pub fn up(cfg: &Config) -> Result<()> {
    // Re-gate defensively; `main` already prechecked before forking the opener.
    if let Precheck::AlreadyRunning = precheck_up(cfg)? {
        return Ok(());
    }
    let rt = KvmRuntime::new(cfg.pid_file(), cfg.log_file());

    // First run generates + persists the secret pair; later runs reuse it.
    let secrets = Secrets::ensure(&cfg.secrets_file)?;
    // Pull on first run (or after a nuke); a populated rootfs is reused —
    // `update` is the explicit re-pull path.
    if !is_rootfs_present(&cfg.image_dir) {
        println!("pulling image (first run)…");
        crate::image::pull_and_unpack(&cfg.image, &cfg.image_dir)?;
        println!("image unpacked → {}", cfg.image_dir.display());
    }

    // First run creates the /data ext4 image; later runs reuse it (persistent).
    crate::disk::ensure_ext4(&cfg.data_image())?;

    let spec = build_vm_spec(cfg, &secrets, &cfg.image_dir);
    rt.boot(&spec)?;

    println!("booting — waiting for http://localhost:{}…", cfg.port);
    if health::wait_healthy(cfg.port, "/health", HEALTH_TIMEOUT, HEALTH_INTERVAL) {
        // The browser opener was already forked (before the user-namespace switch)
        // and is waiting on this same health signal — nothing to launch here.
        println!("up → http://localhost:{}", cfg.port);
        Ok(())
    } else {
        anyhow::bail!(
            "timed out waiting for the guest to become healthy — see logs: {}",
            cfg.log_file().display()
        );
    }
}

/// A rootfs we can boot: the dir exists and isn't empty. A partial/interrupted
/// pull leaves `remove_dir_all`+recreate behind, so "non-empty" is a sufficient
/// signal that a prior unpack completed.
fn is_rootfs_present(image_dir: &Path) -> bool {
    fs::read_dir(image_dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

/// Stop the microVM if running.
pub fn down(cfg: &Config) -> Result<()> {
    let rt = KvmRuntime::new(cfg.pid_file(), cfg.log_file());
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
/// image tag as a version proxy.
pub fn status(cfg: &Config) -> Result<()> {
    let rt = KvmRuntime::new(cfg.pid_file(), cfg.log_file());
    let running = rt.is_running();
    println!("status   : {}", running_label(running));
    println!("url      : http://localhost:{}", cfg.port);
    // One-shot live probe — a pidfile can be "running" while the guest is mid-boot
    // or wedged, so report what the port actually answers right now.
    let healthy = health::is_healthy(cfg.port, "/health");
    println!("health   : {}", health_label(healthy));
    println!("data dir : {}", cfg.data_dir.display());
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
    // No Saturn /version endpoint exists; the image ref's tag is the only version
    // we can truthfully derive.
    println!("version  : {}", image_version(&cfg.image));
    Ok(())
}

fn running_label(running: bool) -> &'static str {
    if running {
        "running"
    } else {
        "not running"
    }
}

fn health_label(healthy: bool) -> &'static str {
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

/// Tail the guest console log.
pub fn logs(cfg: &Config) -> Result<()> {
    let path = cfg.log_file();
    match fs::read_to_string(&path) {
        Ok(body) => {
            for line in body
                .lines()
                .rev()
                .take(200)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                println!("{line}");
            }
            Ok(())
        }
        Err(_) => {
            println!("no log yet at {}", path.display());
            Ok(())
        }
    }
}

/// Re-pull the image to the latest published bytes (rootfs swapped, `/data`
/// volume untouched — it's a host dir, not part of the rootfs).
pub fn update(cfg: &Config) -> Result<()> {
    println!("pulling {}…", cfg.image);
    crate::image::pull_and_unpack(&cfg.image, &cfg.image_dir)?;
    println!("updated → {}", cfg.image_dir.display());
    Ok(())
}

/// A `data_dir` we must never `remove_dir_all`: a relative path (resolves against
/// cwd), the filesystem root, or the user's home itself. `SATURN_HOME` is
/// user-supplied, so a fat-fingered value must not turn `nuke` into `rm -rf $HOME`.
fn is_dangerous_data_dir(data_dir: &Path, home: Option<&Path>) -> bool {
    !data_dir.is_absolute() || data_dir.parent().is_none() || home == Some(data_dir)
}

/// Stop, then delete the persistent state and secrets — clean slate.
pub fn nuke(cfg: &Config) -> Result<()> {
    down(cfg)?;
    if cfg.secrets_file.exists() {
        fs::remove_file(&cfg.secrets_file)?;
        println!("removed {}", cfg.secrets_file.display());
    }
    let home = directories::BaseDirs::new();
    if is_dangerous_data_dir(&cfg.data_dir, home.as_ref().map(|b| b.home_dir())) {
        anyhow::bail!(
            "refusing to delete suspicious data dir {} (root, relative, or home itself)",
            cfg.data_dir.display()
        );
    }
    if cfg.data_dir.exists() {
        // Under libkrun-direct virtiofs the guest writes through as the host user
        // (no buildah subuid mapping like the reference script had), so a plain
        // recursive remove suffices. The error arm stays as a safety net rather
        // than failing the whole command on a stray permission quirk.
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
    use std::path::{Path, PathBuf};

    fn test_cfg() -> Config {
        Config {
            port: 9000,
            data_dir: PathBuf::from("/home/u/.saturn"),
            secrets_file: PathBuf::from("/home/u/.config/saturn-selfhost/secrets.env"),
            run_dir: PathBuf::from("/run/user/1000/saturn-selfhost"),
            image_dir: PathBuf::from("/home/u/.cache/saturn-selfhost/rootfs"),
            image: "ghcr.io/zer0dot/saturn-tenant:latest".into(),
            cpus: 4,
            mem_mib: 4096,
        }
    }

    fn fixed_secrets() -> Secrets {
        Secrets {
            session_secret: "aa".repeat(32),
            credentials_key: "bb".repeat(32),
        }
    }

    #[test]
    fn spec_carries_the_tenant_env_contract() {
        let spec = build_vm_spec(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"));
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();

        assert_eq!(env["ROLE"], "tenant");
        assert_eq!(env["SATURN_SESSION__SECRET"], "aa".repeat(32));
        assert_eq!(env["SATURN_CREDENTIALS__KEY"], "bb".repeat(32));
        // DBs must live in the root-only /data/state dir, not the volume root —
        // that 0700 dir is what keeps the agent user from reading them.
        assert_eq!(env["SATURN_DATABASE__PATH"], "/data/state/saturn.db");
        assert_eq!(env["VIZ_DB_PATH"], "/data/state/viz.db");
        // Uploads + workspace stay agent-owned under the volume root.
        assert_eq!(env["SATURN_UPLOADS__DIR"], "/data/uploads");
        assert_eq!(env["SATURN_WORKSPACE__ROOT"], "/data/workspace");
        // Bash tool cwd is the 8th key the reference launcher sets — keep it.
        assert_eq!(env["SATURN_TOOLS__BASH__WORKING_DIR"], "/data/workspace");
    }

    #[test]
    fn spec_maps_host_port_to_guest_8080() {
        let spec = build_vm_spec(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"));
        assert_eq!(spec.port_map, (9000, 8080));
    }

    #[test]
    fn data_is_a_block_disk_not_virtiofs() {
        let spec = build_vm_spec(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"));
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
        let spec = build_vm_spec(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"));
        let script = spec.entrypoint.last().unwrap();
        // First disk is /dev/vda mounted at /data; /tmp is a tmpfs; both before
        // the hosts seed and the final exec, in that order.
        let mount_data = script.find("mount /dev/vda /data").unwrap();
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
    fn nuke_refuses_root_relative_or_home() {
        let home = Path::new("/home/u");
        assert!(is_dangerous_data_dir(Path::new("/"), Some(home)));
        assert!(is_dangerous_data_dir(Path::new("relative/dir"), Some(home)));
        assert!(is_dangerous_data_dir(home, Some(home)));
        // The real default is safe.
        assert!(!is_dangerous_data_dir(
            Path::new("/home/u/.saturn"),
            Some(home)
        ));
    }
}
