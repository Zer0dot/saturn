//! libkrun boot path, behind the `libkrun` feature.
//!
//! Links libkrun (via `krun-sys`), so this module only compiles where libkrun
//! and its headers are available (the selfhost nix devShell, or the packaging
//! build). Boot sequence through the libkrun C API:
//!   create ctx → vm config → root + extra mounts as virtiofs shares →
//!   net device → env → exec the entrypoint → fork + `krun_start_enter`.
//!
//! Networking is a real virtio-net device backed by a host-side userspace
//! proxy, not TSI. Adding any net device disables libkrun's TSI backend, giving
//! the guest its own netns — so guest `127.0.0.1` stays guest-internal instead
//! of being executed as a HOST loopback connect (the TSI leak). The backend is
//! passt on Linux (pre-connected unixstream fd, `-t` host->guest forward) and
//! gvproxy on macOS (vfkit unixgram socket, forward via its expose API); both
//! replace `krun_set_port_map`, which returns `-ENOTSUP` with a net device.
//!
//! `krun_start_enter` *becomes* the VM and never returns, so we fork: the child
//! enters the VM (its stdio redirected to the log file); the parent records the
//! child PID and returns, leaving the CLI responsive.
//!
//! Root is a virtiofs share with the reserved `/dev/root` tag (current libkrun
//! has no `krun_set_root`). Extra mounts (the `/data` volume, later local-
//! workspace mounts) are additional virtiofs shares the guest must mount itself,
//! so we prepend `mount -t virtiofs <tag> <guest>` for each to the entrypoint
//! shell line before exec-ing the image entrypoint.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::raw::c_char;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::runtime::{BootEnv, Disk, GvproxySpec, NetSpec, PasstSpec, VmSpec};

/// libkrun's reserved virtiofs tag for the guest root filesystem.
const ROOT_TAG: &str = "/dev/root";

/// Boot `spec`: configure a libkrun context, then fork a child that enters the
/// VM while the parent records its PID to `pid_file`.
pub fn boot(spec: &VmSpec, pid_file: &Path, log_file: &Path) -> Result<()> {
    // Own every CString for the duration of the FFI calls — libkrun borrows the
    // pointers, so they must outlive `krun_start_enter`.
    let ctx = checked("krun_create_ctx", unsafe { krun_sys::krun_create_ctx() })?;
    let ctx = ctx as u32;

    let vcpus = u8::try_from(spec.cpus).context("cpus exceeds libkrun's 255 vCPU limit")?;
    checked("krun_set_vm_config", unsafe {
        krun_sys::krun_set_vm_config(ctx, vcpus, spec.mem_mib)
    })?;

    // Guest console → log file. libkrun no longer writes the console to an
    // inherited stdout (non-tty output goes to its logger), so without this
    // `saturn logs` would show nothing. libkrun truncates this file at VM
    // start, so the net backend must log to its own file (see Config).
    let console_path = cpath(log_file)?;
    checked("krun_set_console_output", unsafe {
        krun_sys::krun_set_console_output(ctx, console_path.as_ptr())
    })?;

    // Root filesystem. Linux uses the default (LinuxComplete) semantics: its
    // single-uid userns remaps the host-owned rootfs to guest-root, so system
    // files (sudo, …) appear owned by uid 0. macOS has no userns, so the host
    // files would show up owned by the invoking host uid and break every root
    // operation — LINUX_SIMPLIFIED ignores stored ownership and reports files as
    // owned by the requesting guest process, which is uid 0 for the entrypoint.
    // Tradeoff: with SIMPLIFIED the rootfs enforces no owner separation, so the
    // guest agent uid can write root-owned rootfs files — an in-guest weakening
    // that the microVM boundary contains. /data (a block device) keeps real ext4
    // ownership, so the secret DB stays agent-unreadable.
    let root_tag = CString::new(ROOT_TAG)?;
    let root_path = cpath(&spec.rootfs)?;
    #[cfg(target_os = "macos")]
    {
        const KRUN_SEMANTICS_LINUX_SIMPLIFIED: u32 = 1;
        checked("krun_add_virtiofs4(root)", unsafe {
            krun_sys::krun_add_virtiofs4(
                ctx,
                root_tag.as_ptr(),
                root_path.as_ptr(),
                0,     // shm_size (DAX window); 0 = none, as the basic add uses
                false, // read_only
                KRUN_SEMANTICS_LINUX_SIMPLIFIED,
            )
        })?;
    }
    #[cfg(not(target_os = "macos"))]
    checked("krun_add_virtiofs(root)", unsafe {
        krun_sys::krun_add_virtiofs(ctx, root_tag.as_ptr(), root_path.as_ptr())
    })?;

    // Block disks (the `/data` ext4 image): added in order, so disk 0 is the
    // guest's first virtio-blk device (`/dev/vda`) — which is what the entrypoint
    // script mounts. Keep CStrings alive across the call.
    let mut keepalive: Vec<CString> = Vec::new();
    let add_disk = |ctx, disk: &Disk, keepalive: &mut Vec<CString>| -> Result<()> {
        let id = CString::new(disk.id.as_str())?;
        let path = cpath(&disk.image)?;
        // disk3 (not the basic krun_add_disk, which defaults to KRUN_SYNC_NONE and
        // silently drops the guest's flushes → nothing persists to the host image).
        // RAW format, no direct-io, KRUN_SYNC_FULL so VIRTIO_BLK_F_FLUSH is honored
        // and the guest's fsyncs land on disk.
        const KRUN_DISK_FORMAT_RAW: u32 = 0;
        const KRUN_SYNC_FULL: u32 = 2;
        checked("krun_add_disk3", unsafe {
            krun_sys::krun_add_disk3(
                ctx,
                id.as_ptr(),
                path.as_ptr(),
                KRUN_DISK_FORMAT_RAW,
                disk.read_only,
                false, // direct_io
                KRUN_SYNC_FULL,
            )
        })?;
        keepalive.push(id);
        keepalive.push(path);
        Ok(())
    };
    for disk in &spec.disks {
        add_disk(ctx, disk, &mut keepalive)?;
    }

    // Boot env: the init preamble mounts it first, sources env.sh, then unmounts.
    // A Block disk must be added AFTER the data disks so its guest node is
    // `/dev/vd` + disks.len() (what the init script mounts); a Share is registered
    // before the user mounts so their `mnt{i}` indices stay stable.
    match &spec.boot_env {
        BootEnv::Block(disk) => add_disk(ctx, disk, &mut keepalive)?,
        BootEnv::Share(share) => {
            let tag = CString::new("bootenv")?;
            let host = cpath(&share.host)?;
            checked("krun_add_virtiofs(bootenv)", unsafe {
                krun_sys::krun_add_virtiofs(ctx, tag.as_ptr(), host.as_ptr())
            })?;
            keepalive.push(tag);
            keepalive.push(host);
        }
    }

    // Extra virtiofs shares (local-workspace mounts), tagged mnt0, mnt1, … The
    // guest-side mounts for these are emitted by build_vm_spec's init script.
    for (i, m) in spec.mounts.iter().enumerate() {
        let tag = CString::new(format!("mnt{i}"))?;
        let host = cpath(&m.host)?;
        checked("krun_add_virtiofs(mount)", unsafe {
            krun_sys::krun_add_virtiofs(ctx, tag.as_ptr(), host.as_ptr())
        })?;
        keepalive.push(tag);
        keepalive.push(host);
    }

    // Real networking via the userspace backend (disables TSI): a net device
    // gives the guest its own netns, so guest 127.0.0.1 no longer maps to the
    // HOST loopback. The host->guest forward rides the backend (passt -t /
    // gvproxy expose), not krun_set_port_map (-ENOTSUP with a net device).
    let mut mac = crate::netcfg::GUEST_MAC;
    match &spec.net {
        NetSpec::Passt(passt) => {
            // Spawn passt host-side, connect to its control socket ourselves,
            // and hand libkrun the pre-connected fd.
            let net_fd = spawn_passt_and_connect(passt, &spec.port_maps)?;
            checked("krun_add_net_unixstream", unsafe {
                krun_sys::krun_add_net_unixstream(
                    ctx,
                    std::ptr::null(),
                    net_fd,
                    mac.as_mut_ptr(),
                    crate::netcfg::COMPAT_NET_FEATURES,
                    0,
                )
            })?;
        }
        NetSpec::Gvproxy(gvproxy) => {
            // Spawn gvproxy host-side and expose the forward over its API; the
            // net device attaches to its vfkit unixgram socket by path (VFKIT
            // flag sends the magic gvproxy's endpoint expects).
            spawn_gvproxy_and_expose(gvproxy, &spec.port_maps)?;
            let vfkit_sock = cpath(&gvproxy.vfkit_sock)?;
            checked("krun_add_net_unixgram", unsafe {
                krun_sys::krun_add_net_unixgram(
                    ctx,
                    vfkit_sock.as_ptr(),
                    -1,
                    mac.as_mut_ptr(),
                    crate::netcfg::COMPAT_NET_FEATURES,
                    crate::netcfg::NET_FLAG_VFKIT,
                )
            })?;
            keepalive.push(vfkit_sock);
        }
    }

    // envp: exactly ONE harmless sentinel, NULL-terminated. libkrun serializes
    // krun_set_exec's envp onto the world-readable guest kernel cmdline, so the
    // real env (ROLE, both secrets, DB paths) is delivered over the boot share and
    // sourced by the guest instead — never here. A NULL envp is not an option: it
    // makes libkrun fall back to passing the FULL host env (leaking host vars and,
    // on any byte >= 128, aborting boot with InvalidAscii), so pass one all-ASCII
    // non-secret var to force an explicit, minimal environment.
    let env_entries: Vec<CString> = vec![CString::new("container=libkrun")?];
    let env_ptrs = null_terminated(&env_entries);

    // Entrypoint: spec.entrypoint is the full argv (`/bin/sh -c "<init script>"`),
    // already assembled by build_vm_spec (disk/tmpfs mounts + hosts seed + exec).
    // exec_path is argv[0]; the argv we pass is the args AFTER it, because libkrun
    // prepends exec_path as argv[0] itself — passing "/bin/sh" again would make it
    // argv[1], a filename the shell tries to exec (the /bin/sh ELF) → garbage
    // syntax error.
    let exec_path = CString::new(
        spec.entrypoint
            .first()
            .map(String::as_str)
            .unwrap_or("/bin/sh"),
    )?;
    let argv_entries: Vec<CString> = spec
        .entrypoint
        .iter()
        .skip(1)
        .map(|a| CString::new(a.as_str()))
        .collect::<std::result::Result<_, _>>()?;
    let argv_ptrs = null_terminated(&argv_entries);
    checked("krun_set_exec", unsafe {
        krun_sys::krun_set_exec(
            ctx,
            exec_path.as_ptr(),
            argv_ptrs.as_ptr(),
            env_ptrs.as_ptr(),
        )
    })?;

    // Fork: child becomes the VM, parent records the PID.
    // SAFETY: fork in a process that has not yet spawned threads (the CLI is
    // single-threaded up to here). The child only calls async-signal-safe libc
    // plus krun_start_enter before it is replaced by the VM.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(std::io::Error::last_os_error()).context("fork for VM child");
    }
    if pid == 0 {
        // Child: redirect stdio to the log, then enter the VM (never returns).
        redirect_child_stdio(log_file);
        unsafe {
            krun_sys::krun_start_enter(ctx);
            // Only reached if start_enter failed — exit so the parent's health
            // wait times out instead of a zombie lingering.
            libc::_exit(1);
        }
    }

    crate::proc::write(pid_file, pid)?;
    Ok(())
}

/// Spawn passt host-side, connect to its control socket, and return the raw fd
/// libkrun's net device attaches to.
///
/// The fd is handed to libkrun pre-connected (not the socket path): the
/// path-variant failed device activation with a vcpu `BadActivate` panic; the
/// pre-connected fd + `COMPAT_NET_FEATURES` is what activates. We `mem::forget`
/// the `UnixStream` so the fd is not closed on drop — it must survive the fork
/// into the VM child (inherited across `fork`; there is no `exec`, so CLOEXEC is
/// irrelevant). passt is recorded to its pidfile so `down` can stop it; it is
/// orphaned to init when `up` exits, so it is not a child we reap.
fn spawn_passt_and_connect(passt: &PasstSpec, port_maps: &[(u16, u16)]) -> Result<RawFd> {
    // Stale socket from a prior boot would make passt fail to bind; clear it.
    let _ = std::fs::remove_file(&passt.sock);
    if let Some(parent) = passt.sock.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let sock = passt
        .sock
        .to_str()
        .context("passt socket path is not UTF-8")?;
    let args = crate::netcfg::passt_args(sock, port_maps);

    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&passt.log_file)
        .ok();
    let mut cmd = Command::new(&passt.bin);
    cmd.args(&args);
    match log {
        Some(f) => {
            let err = f.try_clone().ok();
            cmd.stdout(Stdio::from(f));
            if let Some(err) = err {
                cmd.stderr(Stdio::from(err));
            }
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning passt ({})", passt.bin.display()))?;
    crate::proc::write(&passt.pid_file, child.id() as i32)?;

    // passt creates the socket then accept()s; connect with a bounded retry so a
    // slow start doesn't race us. 5s total (250 × 20ms).
    let mut conn = None;
    for _ in 0..250 {
        if let Ok(s) = UnixStream::connect(&passt.sock) {
            conn = Some(s);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let conn =
        conn.with_context(|| format!("connecting to passt socket {}", passt.sock.display()))?;
    let fd = conn.as_raw_fd();
    std::mem::forget(conn);
    Ok(fd)
}

/// Spawn gvproxy host-side and expose the host->guest forward over its API.
///
/// Same lifecycle as passt: recorded to its pidfile so `down` can stop it,
/// orphaned to init when `up` exits. gvproxy refuses to start when its vfkit
/// socket path already exists, so stale sockets from a prior boot are cleared
/// first. The generated config file is what disables gvproxy's guest->host
/// loopback NAT — it must be (re)written before every spawn.
fn spawn_gvproxy_and_expose(gvproxy: &GvproxySpec, port_maps: &[(u16, u16)]) -> Result<()> {
    let _ = std::fs::remove_file(&gvproxy.vfkit_sock);
    let _ = std::fs::remove_file(&gvproxy.api_sock);
    for p in [&gvproxy.vfkit_sock, &gvproxy.api_sock, &gvproxy.config_file] {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    std::fs::write(&gvproxy.config_file, crate::netcfg::gvproxy_config_yaml())
        .with_context(|| format!("writing {}", gvproxy.config_file.display()))?;

    let vfkit = path_str(&gvproxy.vfkit_sock)?;
    let api = path_str(&gvproxy.api_sock)?;
    let config = path_str(&gvproxy.config_file)?;
    let args = crate::netcfg::gvproxy_args(vfkit, api, config);

    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&gvproxy.log_file)
        .ok();
    let mut cmd = Command::new(&gvproxy.bin);
    cmd.args(&args);
    match log {
        Some(f) => {
            let err = f.try_clone().ok();
            cmd.stdout(Stdio::from(f));
            if let Some(err) = err {
                cmd.stderr(Stdio::from(err));
            }
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning gvproxy ({})", gvproxy.bin.display()))?;
    crate::proc::write(&gvproxy.pid_file, child.id() as i32)?;

    // gvproxy binds its sockets during startup; connect to the API with a
    // bounded retry so a slow start doesn't race us. 5s total (250 × 20ms).
    let mut conn = None;
    for _ in 0..250 {
        if let Ok(s) = UnixStream::connect(&gvproxy.api_sock) {
            conn = Some(s);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut conn =
        conn.with_context(|| format!("connecting to gvproxy API {}", gvproxy.api_sock.display()))?;

    // Expose the host->guest forwards (replaces passt -t / krun_set_port_map).
    // One request per pair: the API takes a single mapping, and the connection
    // is consumed by `read_to_end`, so each pair reconnects.
    for (i, (host_port, guest_port)) in port_maps.iter().copied().enumerate() {
        if i > 0 {
            conn = UnixStream::connect(&gvproxy.api_sock)
                .with_context(|| format!("reconnecting to gvproxy API for {host_port}"))?;
        }
        let request = crate::netcfg::gvproxy_expose_request(host_port, guest_port);
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
        conn.set_write_timeout(Some(Duration::from_secs(5))).ok();
        conn.write_all(request.as_bytes())
            .context("sending gvproxy expose request")?;
        let mut response = Vec::new();
        conn.read_to_end(&mut response)
            .context("reading gvproxy expose response")?;
        let head = String::from_utf8_lossy(&response);
        if !crate::netcfg::http_response_ok(&head) {
            bail!(
                "gvproxy refused the port forward {host_port}->{guest_port}: {}",
                head.lines().next().unwrap_or("(empty response)")
            );
        }
    }
    Ok(())
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str()
        .with_context(|| format!("path not UTF-8: {}", p.display()))
}

/// Point the child's stdout+stderr at the log file (best-effort: a failed
/// redirect must not abort the boot).
fn redirect_child_stdio(log_file: &Path) {
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
    {
        let fd = f.as_raw_fd();
        unsafe {
            libc::dup2(fd, libc::STDOUT_FILENO);
            libc::dup2(fd, libc::STDERR_FILENO);
        }
    }
}

/// A NULL-terminated array of pointers into `entries`. The returned vec borrows
/// `entries`, which the caller must keep alive across the FFI call.
fn null_terminated(entries: &[CString]) -> Vec<*const c_char> {
    let mut ptrs: Vec<*const c_char> = entries.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    ptrs
}

fn cpath(p: &Path) -> Result<CString> {
    CString::new(
        p.to_str()
            .with_context(|| format!("path not UTF-8: {}", p.display()))?,
    )
    .context("path contained a NUL byte")
}

/// libkrun returns 0/positive on success, `-errno` on failure.
fn checked(call: &str, rc: i32) -> Result<i32> {
    if rc < 0 {
        bail!("{call} failed: {}", std::io::Error::from_raw_os_error(-rc));
    }
    Ok(rc)
}
