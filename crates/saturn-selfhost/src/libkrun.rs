//! libkrun boot path (Linux/KVM), behind the `libkrun` feature.
//!
//! Links `libkrun.so` (via `krun-sys`), so this module only compiles where
//! libkrun and its headers are available (the selfhost nix devShell, or the
//! packaging build). It reproduces, through the libkrun C API, the boot the
//! reference `selfhost/saturn-selfhost` script performs via `krunvm`:
//!   create ctx → vm config → root + extra mounts as virtiofs shares →
//!   port-forward → env → exec the entrypoint → fork + `krun_start_enter`.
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
use std::os::raw::c_char;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::runtime::VmSpec;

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

    // Root filesystem.
    let root_tag = CString::new(ROOT_TAG)?;
    let root_path = cpath(&spec.rootfs)?;
    checked("krun_add_virtiofs(root)", unsafe {
        krun_sys::krun_add_virtiofs(ctx, root_tag.as_ptr(), root_path.as_ptr())
    })?;

    // Block disks (the `/data` ext4 image): added in order, so disk 0 is the
    // guest's first virtio-blk device (`/dev/vda`) — which is what the entrypoint
    // script mounts. Keep CStrings alive across the call.
    let mut keepalive: Vec<CString> = Vec::new();
    for disk in &spec.disks {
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
    }

    // Boot env share (tag `bootenv`): the init preamble mounts it first, sources
    // env.sh, then unmounts. Registered before the user mounts so their `mnt{i}`
    // indices stay stable and the add order matches the init-script mount order.
    {
        let tag = CString::new("bootenv")?;
        let host = cpath(&spec.boot_share.host)?;
        checked("krun_add_virtiofs(bootenv)", unsafe {
            krun_sys::krun_add_virtiofs(ctx, tag.as_ptr(), host.as_ptr())
        })?;
        keepalive.push(tag);
        keepalive.push(host);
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

    // Port forwards as "hostport:guestport", NULL-terminated.
    let (host_port, guest_port) = spec.port_map;
    let port_entries = vec![CString::new(format!("{host_port}:{guest_port}"))?];
    let port_ptrs = null_terminated(&port_entries);
    checked("krun_set_port_map", unsafe {
        krun_sys::krun_set_port_map(ctx, port_ptrs.as_ptr())
    })?;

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
