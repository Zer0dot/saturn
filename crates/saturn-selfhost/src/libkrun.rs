//! libkrun boot path (`libkrun` feature; links `krun-sys`).
//!
//! Sequence: ctx → vm config → virtiofs root + disks + shares → net device →
//! exec → fork + `krun_start_enter`, which becomes the VM and never returns.
//! A real net device (passt on Linux, gvproxy on macOS) disables TSI, so guest
//! `127.0.0.1` never reaches host loopback; the backend owns port forwards.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::raw::c_char;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::runtime::{BootEnv, Disk, GvproxySpec, NetSpec, PasstSpec, PortMap, VmSpec};

/// libkrun's reserved virtiofs tag for the guest root filesystem.
const ROOT_TAG: &str = "/dev/root";

/// Boot `spec`: configure a libkrun context, then fork a child that enters the
/// VM while the parent records its PID to `pid_file`.
pub fn boot(spec: &VmSpec, pid_file: &Path, log_file: &Path) -> Result<()> {
    // libkrun copies the C strings; keep them alive through their FFI calls.
    let ctx = checked("krun_create_ctx", unsafe { krun_sys::krun_create_ctx() })?;
    let ctx = ctx as u32;

    let vcpus = u8::try_from(spec.cpus).context("cpus exceeds libkrun's 255 vCPU limit")?;
    checked("krun_set_vm_config", unsafe {
        krun_sys::krun_set_vm_config(ctx, vcpus, spec.mem_mib)
    })?;

    // Without this the guest console never reaches `saturn logs`.
    // libkrun truncates the console log at VM start; backends log elsewhere.
    let console_path = cpath(log_file)?;
    checked("krun_set_console_output", unsafe {
        krun_sys::krun_set_console_output(ctx, console_path.as_ptr())
    })?;

    // Source-enforced RO is required when virtiofs reports caller-relative owners.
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
                0,    // shm_size (DAX window)
                true, // read_only
                KRUN_SEMANTICS_LINUX_SIMPLIFIED,
            )
        })?;
    }
    #[cfg(not(target_os = "macos"))]
    checked("krun_add_virtiofs4(root)", unsafe {
        krun_sys::krun_add_virtiofs4(ctx, root_tag.as_ptr(), root_path.as_ptr(), 0, true, 0)
    })?;

    // Add order fixes guest device nodes: disk 0 is `/dev/vda`.
    let mut keepalive: Vec<CString> = Vec::new();
    let add_disk = |ctx, disk: &Disk, keepalive: &mut Vec<CString>| -> Result<()> {
        let id = CString::new(disk.id.as_str())?;
        let path = cpath(&disk.image)?;
        // KRUN_SYNC_FULL: krun_add_disk's SYNC_NONE drops guest flushes.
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

    // A Block boot env goes after the data disks: node `/dev/vd` + disks.len().
    match &spec.boot_env {
        BootEnv::Block(disk) => add_disk(ctx, disk, &mut keepalive)?,
        BootEnv::Share(share) => {
            let tag = CString::new("bootenv")?;
            let host = cpath(&share.host)?;
            checked("krun_add_virtiofs(bootenv)", unsafe {
                krun_sys::krun_add_virtiofs4(ctx, tag.as_ptr(), host.as_ptr(), 0, true, 0)
            })?;
            keepalive.push(tag);
            keepalive.push(host);
        }
    }

    // Tags `mnt{i}` must match the init script's mount order.
    for (i, m) in spec.mounts.iter().enumerate() {
        let tag = CString::new(format!("mnt{i}"))?;
        let host = cpath(&m.host)?;
        checked("krun_add_virtiofs(mount)", unsafe {
            krun_sys::krun_add_virtiofs4(ctx, tag.as_ptr(), host.as_ptr(), 0, !m.writable, 0)
        })?;
        keepalive.push(tag);
        keepalive.push(host);
    }

    // Forwards ride the backend; krun_set_port_map is -ENOTSUP with a net dev.
    let mut mac = crate::netcfg::GUEST_MAC;
    // Held across fork: the VM child owns this fd; dropped on return.
    let _passt_stream = match &spec.net {
        NetSpec::Passt(passt) => {
            let stream = spawn_passt_and_connect(passt, &spec.port_maps)?;
            checked("krun_add_net_unixstream", unsafe {
                krun_sys::krun_add_net_unixstream(
                    ctx,
                    std::ptr::null(),
                    stream.as_raw_fd(),
                    mac.as_mut_ptr(),
                    crate::netcfg::COMPAT_NET_FEATURES,
                    0,
                )
            })?;
            Some(stream)
        }
        NetSpec::Gvproxy(gvproxy) => {
            // The VFKIT flag sends the magic gvproxy's endpoint expects.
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
            None
        }
    };

    // envp rides the world-readable guest cmdline, so it carries no secret.
    // One sentinel, never NULL: a NULL envp makes libkrun pass the host env.
    let env_entries: Vec<CString> = vec![CString::new("container=libkrun")?];
    let env_ptrs = null_terminated(&env_entries);

    // libkrun prepends exec_path as argv[0], so argv starts at entrypoint[1].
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

    // SAFETY: the CLI is single-threaded here; the child only calls
    // async-signal-safe libc and krun_start_enter.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(std::io::Error::last_os_error()).context("fork for VM child");
    }
    if pid == 0 {
        redirect_child_stdio(log_file);
        unsafe {
            krun_sys::krun_start_enter(ctx);
            // Reached only when start_enter failed.
            libc::_exit(1);
        }
    }

    crate::proc::write_app(pid_file, pid, spec.port_maps[0].host)?;
    Ok(())
}

/// Spawn passt and return the connected control stream for libkrun's net
/// device. The socket-path variant fails activation (`BadActivate`).
fn spawn_passt_and_connect(passt: &PasstSpec, port_maps: &[PortMap]) -> Result<UnixStream> {
    // A stale socket makes passt fail to bind.
    let _ = std::fs::remove_file(&passt.sock);
    if let Some(parent) = passt.sock.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    let sock = passt
        .sock
        .to_str()
        .context("passt socket path is not UTF-8")?;
    let args = crate::netcfg::passt_args(sock, port_maps);

    spawn_logged("passt", &passt.bin, &args, &passt.log_file, &passt.pid_file)?;
    connect_retry(&passt.sock, "passt socket")
}

/// Spawn a host-side net backend with stdout/stderr appended to `log` (or
/// discarded if it can't open) and record its pid for `down`.
fn spawn_logged(
    what: &str,
    bin: &Path,
    args: &[String],
    log: &Path,
    pid_file: &Path,
) -> Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .ok();
    let mut cmd = Command::new(bin);
    cmd.args(args);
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
        .with_context(|| format!("spawning {what} ({})", bin.display()))?;
    crate::proc::write(pid_file, child.id() as i32)
}

/// Connect to a socket the just-spawned backend binds, retrying for up to 5s.
fn connect_retry(sock: &Path, what: &str) -> Result<UnixStream> {
    for _ in 0..250 {
        if let Ok(s) = UnixStream::connect(sock) {
            return Ok(s);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    UnixStream::connect(sock).with_context(|| format!("connecting to {what} {}", sock.display()))
}

/// Spawn gvproxy and expose the host->guest forwards over its API. gvproxy
/// refuses to start over an existing vfkit socket; the config file written
/// here is what disables its guest->host loopback NAT.
fn spawn_gvproxy_and_expose(gvproxy: &GvproxySpec, port_maps: &[PortMap]) -> Result<()> {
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

    spawn_logged(
        "gvproxy",
        &gvproxy.bin,
        &args,
        &gvproxy.log_file,
        &gvproxy.pid_file,
    )?;
    let mut conn = connect_retry(&gvproxy.api_sock, "gvproxy API")?;

    // One mapping per request; `read_to_end` consumes the connection.
    for (i, map) in port_maps.iter().enumerate() {
        if i > 0 {
            conn = UnixStream::connect(&gvproxy.api_sock)
                .with_context(|| format!("reconnecting to gvproxy API for {}", map.host))?;
        }
        let request = crate::netcfg::gvproxy_expose_request(map);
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
                "gvproxy refused the port forward {}->{}: {}",
                map.host,
                map.guest,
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

/// Point the child's stdout+stderr at the log file, best-effort.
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

/// NULL-terminated pointers into `entries`, which must outlive the FFI call.
fn null_terminated(entries: &[CString]) -> Vec<*const c_char> {
    let mut ptrs: Vec<*const c_char> = entries.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    ptrs
}

fn cpath(p: &Path) -> Result<CString> {
    CString::new(path_str(p)?).context("path contained a NUL byte")
}

/// libkrun returns 0/positive on success, `-errno` on failure.
fn checked(call: &str, rc: i32) -> Result<i32> {
    if rc < 0 {
        bail!("{call} failed: {}", std::io::Error::from_raw_os_error(-rc));
    }
    Ok(rc)
}
