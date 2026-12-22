//! One invocation of a catalog snapshot. Managed: only the caller's data views
//! cross the job boundary and the immutable baseline supplies system runtimes.
//! Native: a host-user subprocess in the caller's workspace.
use super::ToolContext;
use crate::tool_catalog::Package;
use serde_json::Value;
use std::future::Future;
use std::path::{Component, Path};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

const INPUT: usize = 256 * 1024;
const STDOUT: usize = 256 * 1024;
const STDERR: usize = 16 * 1024;

pub(crate) async fn run<F>(
    ctx: &ToolContext<'_>,
    package: &Package,
    arguments: &Value,
    broker: impl FnOnce(UnixStream) -> F,
) -> Result<Value, String>
where
    F: Future<Output = Result<(), String>>,
{
    if super::agent_ns::try_from_bash_config(&ctx.config.bash)?.is_none() {
        return native::run_job(ctx, package, arguments, broker).await;
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("tool jobs require the managed Linux worker".into())
    }
    #[cfg(target_os = "linux")]
    linux::run_job(ctx, package, arguments, broker).await
}

fn deadline(ctx: &ToolContext<'_>) -> tokio::time::Instant {
    tokio::time::Instant::now()
        + std::time::Duration::from_millis(
            ctx.config
                .bash
                .default_timeout_ms
                .min(ctx.config.bash.max_timeout_ms)
                .min(120_000),
        )
}

fn encode_input(arguments: &Value) -> Result<Vec<u8>, String> {
    let mut input = vec![0; INPUT];
    let mut buffer = std::io::Cursor::new(input.as_mut_slice());
    serde_json::to_writer(&mut buffer, arguments)
        .map_err(|_| "tool arguments exceed byte limit")?;
    let used = buffer.position() as usize;
    input.truncate(used);
    Ok(input)
}

fn check_platform(package: &Package) -> Result<(), String> {
    if let Some(os) = &package.manifest.requirements.platform {
        let here = std::env::consts::OS;
        if os != here && *os != format!("{here}-{}", std::env::consts::ARCH) {
            return Err(format!("incompatible package platform: {os}"));
        }
    }
    Ok(())
}

/// Writes the job input and closes stdin; a job that exits early is not an error.
async fn write_input(mut stdin: impl AsyncWrite + Unpin, input: &[u8]) -> Result<(), String> {
    match stdin.write_all(input).await {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

fn job_output(exit: std::process::ExitStatus, out: &[u8], err: &[u8]) -> Result<Value, String> {
    if !exit.success() {
        return Err(format!(
            "tool exited {exit}: {}",
            String::from_utf8_lossy(err)
        ));
    }
    serde_json::from_slice(out).map_err(|e| format!("invalid tool JSON output: {e}"))
}

fn exposable(ctx: &ToolContext<'_>, path: &Path) -> bool {
    !(ctx.protected_paths.is_protected_canonical(path)
        || ctx
            .protected_paths
            .paths()
            .iter()
            .any(|denied| denied.starts_with(path))
        || (ctx.sandbox.enabled
            && !ctx
                .sandbox
                .allowed_roots
                .iter()
                .any(|r| path.starts_with(r))))
}

fn relative(s: &str) -> bool {
    !s.is_empty()
        && s.split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\0'))
        && Path::new(s)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

async fn bounded(
    reader: impl AsyncRead + Unpin,
    limit: usize,
    name: &str,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        Err(format!("{name} exceeds {limit} bytes"))
    } else {
        Ok(bytes)
    }
}

#[path = "tool_job/native.rs"]
mod native;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{CString, OsString};
    use std::fs::{self, File};
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream as StdStream;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;

    // Removing bounded, but potentially many, staged files isn't executor work.
    struct Stage(Option<tempfile::TempDir>);
    impl Drop for Stage {
        fn drop(&mut self) {
            if let Some(dir) = self.0.take() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || drop(dir));
                }
            }
        }
    }

    fn msg(e: io::Error) -> String {
        e.to_string()
    }

    // Pin all components, not just the final directory. Never open a
    // caller-writable symlink as the trusted core to decide what to bind.
    fn pin_view_at(dirfd: i32, path: &Path) -> io::Result<File> {
        #[repr(C)]
        struct How {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = How {
            flags: (libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY) as u64,
            mode: 0,
            resolve: 0x04 | if dirfd == libc::AT_FDCWD { 0 } else { 0x10 }, /* NO_SYMLINKS | IN_ROOT */
        };
        let path = CString::new(path.as_os_str().as_bytes())?;
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dirfd,
                path.as_ptr(),
                &how,
                size_of::<How>(),
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd as i32) })
        }
    }

    fn pin_view(path: &Path) -> io::Result<File> {
        pin_view_at(libc::AT_FDCWD, path)
    }

    fn mount_tree(dir: &File) -> io::Result<File> {
        // A descriptor for a path in core's mount namespace isn't directly
        // bind-mountable after unshare. Transfer a *detached* mount tree.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_open_tree,
                dir.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_RECURSIVE | libc::O_CLOEXEC | 1, /* OPEN_TREE_CLONE */
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd as i32) })
        }
    }

    fn mount_points(s: &str) -> impl Iterator<Item = (PathBuf, bool)> + '_ {
        s.lines().filter_map(|line| {
            let (paths, fs) = line.split_once(" - ")?;
            let point = paths
                .split_whitespace()
                .nth(4)?
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\");
            Some((PathBuf::from(point), fs.starts_with("virtiofs ")))
        })
    }

    fn flags(f: &File) -> io::Result<libc::c_ulong> {
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::fstatvfs(f.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { stat.assume_init() }.f_flag)
    }

    fn job_mounts(
        ns: &crate::tools::agent_ns::AgentNs,
        views: &mut Vec<PathBuf>,
        sandbox: &crate::tools::sandbox::SandboxPolicy,
        protected: &crate::tools::protected::ProtectedPaths,
    ) -> Result<Vec<File>, String> {
        use std::collections::BTreeSet;
        let core_info = fs::read_to_string("/proc/self/mountinfo").map_err(msg)?;
        let worker_info = ns.worker_mountinfo()?;
        let workroot = views[1]
            .parent()
            .ok_or("invalid shared workspace")?
            .to_owned();
        let shares: BTreeSet<_> = mount_points(&core_info)
            .filter(|(path, host)| {
                *host
                    && path.starts_with(&workroot)
                    && path != &workroot
                    && !path.starts_with(workroot.join("agents"))
            })
            .map(|(p, _)| p)
            .collect();
        for share in shares {
            if !views.iter().any(|v| share.starts_with(v))
                && !protected.is_protected_canonical(&share)
                && !protected.paths().iter().any(|p| p.starts_with(&share))
                && (!sandbox.enabled || sandbox.allowed_roots.iter().any(|r| share.starts_with(r)))
            {
                views.push(share);
            }
        }
        // Never import worker-created submounts or a core view more permissive
        // than the worker's. Check each nested mount, including RO/idmapped
        // virtiofs grants, against the pinned worker root. Clone only core's
        // authoritative tree, with all its original flags and idmaps intact.
        let points: BTreeSet<PathBuf> = views
            .iter()
            .cloned()
            .chain(
                mount_points(&core_info)
                    .chain(mount_points(&worker_info))
                    .map(|(p, _)| p)
                    .filter(|p| views.iter().any(|v| p.starts_with(v))),
            )
            .collect();
        let worker = ns.root_fd()?;
        let mut trees = std::collections::HashMap::new();
        for path in points {
            let core = pin_view(&path).map_err(msg)?;
            let inner = pin_view_at(worker, &path).map_err(msg)?;
            let a = core.metadata().map_err(msg)?;
            let b = inner.metadata().map_err(msg)?;
            if (a.dev(), a.ino(), a.uid(), a.gid()) != (b.dev(), b.ino(), b.uid(), b.gid())
                || (flags(&inner).map_err(msg)?
                    & (libc::ST_RDONLY | libc::ST_NOEXEC)
                    & !flags(&core).map_err(msg)?)
                    != 0
            {
                return Err("worker workspace mount differs from the trusted grant".into());
            }
            if views.contains(&path) {
                trees.insert(path, mount_tree(&core).map_err(msg)?);
            }
        }
        views
            .iter()
            .map(|p| {
                trees
                    .remove(p)
                    .ok_or_else(|| "missing workspace mount".into())
            })
            .collect()
    }

    fn views(ctx: &ToolContext<'_>, data: &Path) -> Result<[PathBuf; 3], String> {
        let root = data.join("workspace");
        let ws = root.join("agents").join(ctx.agent_id);
        let shared = root.join("shared");
        let uploads = data.join("uploads");
        if Path::new(ctx.agent_id).file_name() != Some(ctx.agent_id.as_ref())
            || !ctx.workspace.enabled
            || Path::new(&ctx.workspace.root) != root
            || ctx.workspace_dir != Some(&ws)
            || ctx.shared_dir != Some(&shared)
            || Path::new(ctx.uploads_dir) != uploads
        {
            return Err("tool jobs require the caller's private managed workspace".into());
        }
        for p in [&ws, &shared, &uploads] {
            if !exposable(ctx, p) {
                return Err("protected workspace cannot be exposed to a tool job".into());
            }
        }
        Ok([ws, shared, uploads])
    }

    fn stage(root: &Path, views: &[PathBuf], package: &Package) -> io::Result<()> {
        for target in [
            "usr",
            "etc/ssl",
            "etc/alternatives",
            "dev",
            "tmp",
            "proc",
            ".old",
            "tool",
        ] {
            fs::create_dir_all(root.join(target))?;
        }
        for target in views {
            fs::create_dir_all(root.join(target.strip_prefix("/").unwrap()))?;
        }
        for name in ["bin", "sbin", "lib", "lib64"] {
            symlink(format!("usr/{name}"), root.join(name))?;
        }
        for name in ["null", "zero", "random", "urandom"] {
            File::create(root.join("dev").join(name))?;
        }
        symlink("/proc/self/fd", root.join("dev/fd"))?;
        fs::write(root.join("etc/resolv.conf"), "nameserver 10.0.2.3\n")?;
        fs::write(
            root.join("etc/hosts"),
            "127.0.0.1 localhost\n::1 localhost\n",
        )?;
        if !relative(&package.manifest.entrypoint) {
            return Err(io::Error::other("invalid catalog entrypoint"));
        }
        for file in &package.files {
            if !relative(&file.path) {
                return Err(io::Error::other("invalid catalog path"));
            }
            let dest = root.join("tool").join(&file.path);
            fs::create_dir_all(dest.parent().unwrap())?;
            let mut out = File::create_new(dest)?;
            out.write_all(&file.bytes)?;
            out.set_permissions(fs::Permissions::from_mode(if file.executable {
                0o555
            } else {
                0o444
            }))?;
        }
        Ok(())
    }

    fn socketpair() -> io::Result<(UnixStream, StdStream)> {
        let (host, child) = StdStream::pair()?;
        host.set_nonblocking(true)?;
        Ok((UnixStream::from_std(host)?, child))
    }

    pub(super) async fn run_job<F>(
        ctx: &ToolContext<'_>,
        package: &Package,
        arguments: &Value,
        broker: impl FnOnce(UnixStream) -> F,
    ) -> Result<Value, String>
    where
        F: Future<Output = Result<(), String>>,
    {
        let deadline = deadline(ctx);
        let data = Path::new(&ctx.workspace.root)
            .parent()
            .ok_or("missing canvas root")?
            .to_owned();
        let mut paths = views(ctx, &data)?.to_vec();
        check_platform(package)?;
        let input = encode_input(arguments)?;
        let package = package.clone(); // catalog bounds package bytes/count before resolution
        let bash = ctx.config.bash.clone();
        let sandbox = ctx.sandbox.clone();
        let protected = ctx.protected_paths.clone();
        let (action, target_action) = socketpair().map_err(msg)?;
        let (control, target_control) = socketpair().map_err(msg)?;
        let setup = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let ns = crate::tools::agent_ns::require_from_bash_config(&bash)?;
            let (verified_data, [uid, gid]) = ns.job_layout()?;
            if data != verified_data {
                return Err("workspace does not belong to managed domain".into());
            }
            let dirs = job_mounts(&ns, &mut paths, &sandbox, &protected)?;
            let tmp = tempfile::Builder::new()
                .prefix("saturn-job-")
                .tempdir_in("/run")
                .map_err(msg)?;
            let root = tmp.path().join("root");
            stage(&root, &paths, &package).map_err(msg)?;
            if std::time::Instant::now() >= deadline.into_std() {
                return Err("tool job timed out during setup".into());
            }
            let fdarg = |fd: i32| OsString::from(fd.to_string());
            let mut argv: Vec<OsString> = vec![
                root.into(),
                data.join("agentroot/base").into(),
                format!("{uid}:{gid}").into(),
                fdarg(target_control.as_raw_fd()),
                fdarg(target_action.as_raw_fd()),
            ];
            let mut inherit = vec![target_action.as_raw_fd(), target_control.as_raw_fd()];
            for (dir, path) in dirs.iter().zip(&paths) {
                argv.extend([fdarg(dir.as_raw_fd()), path.as_os_str().into()]);
                inherit.push(dir.as_raw_fd());
            }
            argv.push("--".into());
            argv.push(Path::new("/tool").join(&package.manifest.entrypoint).into());
            argv.extend(
                package
                    .manifest
                    .requirements
                    .dependencies
                    .iter()
                    .map(OsString::from),
            );
            let mut cmd = ns.tool_job_command(&argv, inherit)?;
            let child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(false)
                .spawn()
                .map_err(|e| format!("tool job launch failed: {e}"))?;
            Ok((child, Stage(Some(tmp))))
        });
        let (mut child, _stage) = tokio::time::timeout_at(deadline, setup)
            .await
            .map_err(|_| "tool job timed out during setup")?
            .map_err(|e| e.to_string())??;
        let (cr, mut cancel) = control.into_split();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        // On future drop, the control socket closes. The monitor kills and
        // waitpid()s PID1 (including descendants which made new sessions).
        let result = tokio::time::timeout_at(deadline, async {
            if tokio::time::Instant::now() >= deadline {
                return Err("tool job timed out during setup".into());
            }
            cancel.write_all(b"G").await.map_err(msg)?;
            let execute = async {
                let (_, out, err, status, exit) = tokio::try_join!(
                    write_input(stdin, &input),
                    bounded(stdout, STDOUT, "stdout"),
                    bounded(stderr, STDERR, "stderr"),
                    bounded(cr, 4096, "launcher status"),
                    async { child.wait().await.map_err(msg) }
                )?;
                let status = String::from_utf8_lossy(&status);
                let diagnostic = status.strip_prefix("exec\n").unwrap_or(&status).trim();
                if !diagnostic.is_empty() {
                    return Err(diagnostic.into());
                }
                if status.is_empty() {
                    return Err("tool job launch failed".into());
                }
                job_output(exit, &out, &err)
            };
            // The relay stops accepting frames on main exit. Success needs a
            // clean broker EOF, not just JSON. A ready terminal action result
            // wins over a concurrent process exit (including pending approval).
            tokio::try_join!(biased; broker(action), execute).map(|(_, out)| out)
        })
        .await
        .unwrap_or_else(|_| Err("tool job timed out".into()));
        // On all reporting paths wait for namespace destruction, not merely
        // for the first output pipe or the entrypoint's process group.
        let _ = cancel.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .map_err(|_| "tool job teardown not confirmed; monitor retains ownership")?
            .map_err(msg)?;
        result
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn workspace_mount_rejects_symlinks_in_any_component() {
            let tmp = tempfile::tempdir().unwrap();
            let real = tmp.path().join("source");
            fs::create_dir_all(real.join("child")).unwrap();
            assert!(pin_view(&real.join("child")).is_ok());
            let alias = tmp.path().join("alias");
            symlink(&real, &alias).unwrap();
            assert!(pin_view(&alias).is_err());
            assert!(pin_view(&alias.join("child")).is_err());
        }

        #[tokio::test]
        async fn separate_stream_limits_reject_only_the_overflow() {
            for (name, cap) in [("stdout", STDOUT), ("stderr", STDERR)] {
                let data = vec![0; cap + 1];
                assert_eq!(bounded(&data[..cap], cap, name).await.unwrap().len(), cap);
                assert!(bounded(data.as_slice(), cap, name)
                    .await
                    .unwrap_err()
                    .contains(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_catalog::{Manifest, Requirements};
    use std::env::consts::{ARCH, OS};

    #[test]
    fn packages_run_only_on_their_declared_platform() {
        for (platform, accepted) in [
            (None, true),
            (Some(OS.to_string()), true),
            (Some(format!("{OS}-{ARCH}")), true),
            (Some("plan9".to_string()), false),
            (Some(format!("plan9-{ARCH}")), false),
            (Some(format!("{OS}-pdp11")), false),
        ] {
            let package = Package {
                manifest: Manifest {
                    version: 1,
                    name: "p".into(),
                    description: String::new(),
                    entrypoint: "run".into(),
                    input_schema: Value::Null,
                    output_schema: Value::Null,
                    requirements: Requirements {
                        platform: platform.clone(),
                        ..Default::default()
                    },
                },
                files: Vec::new(),
                revision: String::new(),
            };
            let expected = match platform {
                Some(os) if !accepted => Err(format!("incompatible package platform: {os}")),
                _ => Ok(()),
            };
            assert_eq!(check_platform(&package), expected);
        }
    }
}
