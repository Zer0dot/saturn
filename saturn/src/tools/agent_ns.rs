//! Pinned handles for the managed agent execution domain.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::{fs::File, os::fd::AsRawFd, sync::Arc};

/// Where agent processes and agent file access execute; fixed at startup.
#[derive(Debug, Clone)]
pub enum ExecDomain {
    /// Every agent action joins the pinned VM namespace this config names.
    Managed(Box<crate::config::BashConfig>),
    /// Agents run as the host user; no namespace, VM or UID boundary.
    Native,
}

static EXEC_DOMAIN: std::sync::OnceLock<ExecDomain> = std::sync::OnceLock::new();

/// The installed domain; `None` only before startup (library and tests).
pub fn exec_domain() -> Option<&'static ExecDomain> {
    EXEC_DOMAIN.get()
}

pub(crate) fn managed_config() -> Option<&'static crate::config::BashConfig> {
    match EXEC_DOMAIN.get() {
        Some(ExecDomain::Managed(config)) => Some(config),
        _ => None,
    }
}

pub fn is_native() -> bool {
    matches!(EXEC_DOMAIN.get(), Some(ExecDomain::Native))
}

pub async fn initialize_runtime(config: &crate::Config) -> Result<(), String> {
    let hosted_vm =
        std::env::var_os("FLY_MACHINE_ID").is_some() && std::env::var_os("FLY_APP_NAME").is_some();
    let domain = resolve_exec_domain(config, hosted_vm).await?;
    EXEC_DOMAIN
        .set(domain)
        .map_err(|_| "isolation already initialized".to_string())
}

/// Startup guard: an explicit, valid domain or refusal. Managed never degrades
/// to native; native needs an explicit opt-in and no isolation settings.
pub async fn resolve_exec_domain(
    config: &crate::Config,
    hosted_vm: bool,
) -> Result<ExecDomain, String> {
    let managed = config.selfhost.managed_vm || hosted_vm;
    if managed && config.selfhost.native {
        return Err("selfhost.native conflicts with the managed VM execution domain".into());
    }
    if !managed && !config.selfhost.native {
        return Err(
            "run Saturn through saturn-selfhost, or set selfhost.native for host execution".into(),
        );
    }
    #[cfg(feature = "hosted")]
    let verified_human =
        managed && config.tenant.owner.is_some() && config.tenant.edge_proof.is_some();
    #[cfg(not(feature = "hosted"))]
    let verified_human = false;
    if !verified_human
        && config
            .selfhost
            .operator_token
            .as_ref()
            .is_none_or(|token| token.len() < 32)
    {
        return Err("startup requires a launcher-issued human operator capability".into());
    }
    let bash = &config.tools.bash;
    if !managed {
        if bash.namespace_pid_file.is_some()
            || bash.namespace_root.is_some()
            || bash.user.is_some()
            || bash.home.is_some()
        {
            return Err(
                "native mode runs as the host user; remove tools.bash isolation keys".into(),
            );
        }
        return Ok(ExecDomain::Native);
    }
    require_from_bash_config(bash)?;
    super::agent_fs::validate_domain(bash).await?;
    Ok(ExecDomain::Managed(Box::new(bash.clone())))
}

/// Native startup gate on the canvas tool-approval mode, checked once the
/// database is open. Managed domains are unaffected.
pub async fn require_native_approval(
    pool: &sqlx::SqlitePool,
    config: &crate::Config,
) -> Result<(), String> {
    let native = is_native();
    crate::approval::set_native_hint(native);
    check_native_approval(pool, config, native).await
}

async fn check_native_approval(
    pool: &sqlx::SqlitePool,
    config: &crate::Config,
    native: bool,
) -> Result<(), String> {
    let mode = crate::approval::mode_for(pool, native).await;
    native_off_refusal(native, config, mode).map_or(Ok(()), Err)
}

/// Why `mode` is refused in this execution domain, if it is.
pub fn native_off_refusal(
    native: bool,
    config: &crate::Config,
    mode: crate::approval::Mode,
) -> Option<String> {
    let refused =
        native && mode == crate::approval::Mode::Off && !config.selfhost.allow_unapproved_native;
    refused.then(|| {
        "tool approval is off in native mode; set it to auto, or set \
         selfhost.allow_unapproved_native = true to run agents unapproved"
            .to_string()
    })
}

pub(crate) fn valid_environment_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) struct AgentNsPrograms<'a> {
    pub nsenter: &'a Path,
    pub env: &'a Path,
    pub bash: &'a Path,
}

#[derive(Debug, Clone)]
pub struct AgentNs {
    anchor_pid: i32,
    start_time: u64,
    root: PathBuf,
    home: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    handles: Option<Arc<NamespaceHandles>>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct NamespaceHandles {
    root_ids: [u32; 2],
    user: File,
    mount: File,
    pid: File,
    net: File,
    ipc: File,
    root: File,
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
struct Manifest {
    version: u32,
    pid: i32,
    start_time: u64,
    root: PathBuf,
}

impl PartialEq for AgentNs {
    fn eq(&self, other: &Self) -> bool {
        self.anchor_pid == other.anchor_pid
            && self.start_time == other.start_time
            && self.root == other.root
            && self.home == other.home
    }
}
impl Eq for AgentNs {}

impl AgentNs {
    pub fn load(pid_file: &Path, root: &Path, home: Option<&Path>) -> Option<Self> {
        Self::checked(pid_file, root, home).ok()
    }

    pub fn checked(pid_file: &Path, root: &Path, home: Option<&Path>) -> Result<Self, String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pid_file, root, home);
            Err("agent execution requires the managed Linux VM".into())
        }
        #[cfg(target_os = "linux")]
        {
            let manifest = read_manifest(pid_file, root)?;
            Self::pin(&manifest, root, home, None)
        }
    }

    /// Pin the live anchor named by `manifest`, optionally requiring that its
    /// user namespace maps root to `agent_ids` (uid, gid).
    #[cfg(target_os = "linux")]
    fn pin(
        manifest: &Manifest,
        root: &Path,
        home: Option<&Path>,
        agent_ids: Option<[u32; 2]>,
    ) -> Result<Self, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let pid = manifest.pid;
        let mut root_ids = [0; 2];
        for (index, (kind, core_id)) in [("uid_map", uid), ("gid_map", gid)].into_iter().enumerate()
        {
            let maps = std::fs::read_to_string(format!("/proc/{pid}/{kind}"))
                .map_err(|e| format!("cannot inspect agent identity: {e}"))?;
            let ranges = parse_identity_map(&maps)?;
            root_ids[index] = mapped_root_identity(&ranges)?;
            if mapping_contains(&ranges, core_id) {
                return Err(format!("agent {kind} includes core identity"));
            }
            if agent_ids.is_some_and(|ids| ids[index] != root_ids[index]) {
                return Err(format!(
                    "worker {kind} does not map the configured agent identity"
                ));
            }
        }
        let open_namespace = |kind: &str| -> Result<File, String> {
            let path = format!("/proc/{pid}/ns/{kind}");
            let file = File::open(&path).map_err(|e| format!("cannot pin {kind}: {e}"))?;
            let target = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
                .map_err(|e| e.to_string())?;
            let ours =
                std::fs::read_link(format!("/proc/self/ns/{kind}")).map_err(|e| e.to_string())?;
            if target == ours {
                return Err(format!("agent shares core {kind} namespace"));
            }
            Ok(file)
        };
        let mount = open_namespace("mnt")?;
        // The worker pivots its namespace root before readiness. Pin its
        // actual kernel process root, not the obsolete pre-pivot overlay path.
        // PID/start identity is rechecked after all handles are acquired.
        let pinned_root = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(format!("/proc/{pid}/root"))
            .map_err(|e| format!("cannot pin worker kernel root: {e}"))?;
        let handles = NamespaceHandles {
            root_ids,
            user: open_namespace("user")?,
            mount,
            pid: open_namespace("pid")?,
            net: open_namespace("net")?,
            ipc: open_namespace("ipc")?,
            root: pinned_root,
        };
        if process_start_time(pid)? != manifest.start_time {
            return Err("agent anchor changed while pinning isolation".into());
        }
        Ok(Self {
            anchor_pid: pid,
            start_time: manifest.start_time,
            root: root.into(),
            home: home.map(Path::to_path_buf),
            handles: Some(Arc::new(handles)),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(anchor_pid: i32, root: &str, home: Option<&str>) -> Self {
        Self {
            anchor_pid,
            start_time: 0,
            root: root.into(),
            home: home.map(PathBuf::from),
            #[cfg(target_os = "linux")]
            handles: None,
        }
    }

    pub(crate) fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    fn namespace_arg(&self, kind: &str) -> OsString {
        #[cfg(target_os = "linux")]
        if let Some(handles) = &self.handles {
            let fd = match kind {
                "user" => handles.user.as_raw_fd(),
                "mount" => handles.mount.as_raw_fd(),
                "pid" => handles.pid.as_raw_fd(),
                "net" => handles.net.as_raw_fd(),
                "ipc" => handles.ipc.as_raw_fd(),
                _ => unreachable!(),
            };
            return format!("--{kind}=/proc/self/fd/{fd}").into();
        }
        let proc_kind = if kind == "mount" { "mnt" } else { kind };
        format!("--{kind}=/proc/{}/ns/{proc_kind}", self.anchor_pid).into()
    }

    pub(crate) fn argv(
        &self,
        command: &str,
        working_dir: Option<&Path>,
        target_env: &[(OsString, OsString)],
        programs: AgentNsPrograms<'_>,
    ) -> Vec<OsString> {
        let mut argv = self.exec_argv(
            programs.nsenter,
            programs.env,
            working_dir,
            target_env,
            programs.bash,
            &[OsString::from("-c"), command.into()],
        );
        // nsenter pins root/cwd before entry and chroots BEFORE its mandatory
        // PID-namespace fork. No worker-visible process retains a core root/cwd.
        // PID entry forks by default; nsenter has no --fork option.
        argv.shrink_to_fit();
        argv
    }

    fn pinned_root_arg(&self) -> OsString {
        #[cfg(target_os = "linux")]
        if let Some(handles) = &self.handles {
            return format!("/proc/self/fd/{}", handles.root.as_raw_fd()).into();
        }
        self.root.as_os_str().into()
    }

    fn root_option(&self, option: &str) -> OsString {
        let mut value = OsString::from(option);
        value.push(self.pinned_root_arg());
        value
    }

    // Launcher paths, target environment and argv are kept separate to avoid shell quoting.
    pub(crate) fn exec_argv(
        &self,
        nsenter: &Path,
        env: &Path,
        working_dir: Option<&Path>,
        target_env: &[(OsString, OsString)],
        program: &Path,
        args: &[OsString],
    ) -> Vec<OsString> {
        let mut argv = vec![
            nsenter.as_os_str().into(),
            self.namespace_arg("user"),
            self.namespace_arg("mount"),
            self.namespace_arg("pid"),
            self.namespace_arg("net"),
            self.namespace_arg("ipc"),
            self.root_option("--root="),
            self.root_option("--wd="),
            "--setuid".into(),
            "0".into(),
            "--setgid".into(),
            "0".into(),
            "--".into(),
            env.as_os_str().into(),
        ];
        if let Some(dir) = working_dir {
            let mut chdir = OsString::from("--chdir=");
            chdir.push(dir);
            argv.push(chdir);
        }
        argv.extend(
            target_env
                .iter()
                .map(|(key, value)| env_assignment(key, value)),
        );
        argv.push(program.as_os_str().into());
        argv.extend_from_slice(args);
        argv
    }

    /// A package needs this worker's egress/identity, but must not enter its
    /// PID, IPC or writable system mount namespace (in either direction).
    #[cfg(target_os = "linux")]
    pub(crate) fn tool_job_command(
        &self,
        args: &[OsString],
        inherited: Vec<std::os::fd::RawFd>,
    ) -> Result<tokio::process::Command, String> {
        let handles = self.handles.clone().ok_or("missing managed worker")?;
        let mut cmd = tokio::process::Command::new("/usr/local/libexec/saturn-tool-init");
        cmd.current_dir("/").env_clear().args(args);
        // All inputs are prepared in the parent. Only async-signal-safe
        // syscalls between fork and exec. No host env, terminal or ambient fds.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0
                    || libc::setns(handles.net.as_raw_fd(), libc::CLONE_NEWNET) < 0
                    || libc::syscall(
                        libc::SYS_close_range,
                        3u32,
                        u32::MAX,
                        libc::CLOSE_RANGE_CLOEXEC,
                    ) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                for fd in inherited.iter().copied() {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(cmd)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn worker_mountinfo(&self) -> Result<String, String> {
        let info = std::fs::read_to_string(format!("/proc/{}/mountinfo", self.anchor_pid))
            .map_err(|e| e.to_string())?;
        if process_start_time(self.anchor_pid)? != self.start_time {
            return Err("worker generation changed".into());
        }
        Ok(info)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn job_layout(&self) -> Result<(&Path, [u32; 2]), String> {
        let handles = self.handles.as_ref().ok_or("missing managed worker")?;
        let data = self
            .root
            .parent()
            .and_then(Path::parent)
            .filter(|data| data.join("agentroot/merged") == self.root && data.starts_with("/data"))
            .ok_or("invalid managed worker layout")?;
        Ok((data, handles.root_ids))
    }

    pub(crate) fn inherit_handles(&self, command: &mut tokio::process::Command) {
        self.inherit_std_handles(command.as_std_mut());
    }

    pub(crate) fn inherit_std_handles(&self, command: &mut std::process::Command) {
        #[cfg(target_os = "linux")]
        if let Some(handles) = self.handles.clone() {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(move || {
                    for file in [
                        &handles.user,
                        &handles.mount,
                        &handles.pid,
                        &handles.net,
                        &handles.ipc,
                        &handles.root,
                    ] {
                        let fd = file.as_raw_fd();
                        let flags = libc::fcntl(fd, libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    super::worker_mount_policy::install()
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = command;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mount_fd(&self) -> Result<i32, String> {
        self.handles
            .as_ref()
            .map(|h| h.mount.as_raw_fd())
            .ok_or_else(|| "missing mount handle".into())
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn root_fd(&self) -> Result<i32, String> {
        self.handles
            .as_ref()
            .map(|h| h.root.as_raw_fd())
            .ok_or_else(|| "missing root handle".into())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pid_namespace_name(&self) -> Result<PathBuf, String> {
        let h = self.handles.as_ref().ok_or("missing PID handle")?;
        std::fs::read_link(format!("/proc/self/fd/{}", h.pid.as_raw_fd()))
            .map_err(|e| e.to_string())
    }

    pub async fn unused_port(cfg: &crate::config::BashConfig) -> Result<u16, String> {
        let ns = require_from_bash_config(cfg)?;
        #[cfg(target_os = "linux")]
        {
            tokio::task::spawn_blocking(move || {
                ns.in_network(|| {
                    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                        .map_err(|e| e.to_string())?;
                    listener
                        .local_addr()
                        .map(|a| a.port())
                        .map_err(|e| e.to_string())
                })
            })
            .await
            .map_err(|e| e.to_string())?
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = ns;
            Err("demo networking requires the managed VM".into())
        }
    }

    pub fn spawn_app(
        cfg: &crate::config::BashConfig,
        command: &str,
        working_dir: Option<&Path>,
        port: u16,
    ) -> Result<tokio::process::Child, String> {
        let ns = require_from_bash_config(cfg)?;
        let mut environment = vec![("PORT".into(), port.to_string().into())];
        if let Some(home) = ns.home() {
            environment.push(("HOME".into(), home.as_os_str().into()));
        }
        let argv = ns.argv(
            command,
            working_dir,
            &environment,
            AgentNsPrograms {
                nsenter: Path::new("/usr/bin/nsenter"),
                env: Path::new("/usr/bin/env"),
                bash: Path::new("/bin/bash"),
            },
        );
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        ns.inherit_handles(&mut cmd);
        super::sandbox::apply_safe_env(&mut cmd, super::sandbox::SAFE_ENV_FORWARD_MCP);
        // Sole caller transfers immediately to OwnedProcess, which owns group
        // termination before reaping. Other spawn paths retain their own policy.
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.spawn().map_err(|e| e.to_string())
    }

    #[cfg(target_os = "linux")]
    fn in_network<T>(&self, operation: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let handles = self.handles.as_ref().ok_or("missing network handle")?;
        let original = File::open("/proc/thread-self/ns/net").map_err(|e| e.to_string())?;
        if unsafe { libc::setns(handles.net.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
            return Err(format!(
                "cannot enter agent network: {}",
                std::io::Error::last_os_error()
            ));
        }
        struct Restore(File);
        impl Drop for Restore {
            fn drop(&mut self) {
                if unsafe { libc::setns(self.0.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
                    std::process::abort();
                }
            }
        }
        let _restore = Restore(original);
        operation()
    }

    pub async fn connect_tcp_bound(
        cfg: &crate::config::BashConfig,
        port: u16,
        expected: &AgentNs,
    ) -> Result<tokio::net::TcpStream, String> {
        let current = require_from_bash_config(cfg)?;
        if &current != expected {
            return Err("demo registration belongs to an expired worker generation".into());
        }
        current.connect_in_domain(port).await
    }

    async fn connect_in_domain(&self, port: u16) -> Result<tokio::net::TcpStream, String> {
        let ns = self.clone();
        #[cfg(target_os = "linux")]
        {
            let stream =
                tokio::task::spawn_blocking(move || -> Result<std::net::TcpStream, String> {
                    let result = ns.in_network(|| {
                        std::net::TcpStream::connect_timeout(
                            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                            std::time::Duration::from_secs(10),
                        )
                        .map_err(|e| e.to_string())
                    });
                    let stream = result.map_err(|e| e.to_string())?;
                    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
                    Ok(stream)
                })
                .await
                .map_err(|e| e.to_string())??;
            tokio::net::TcpStream::from_std(stream).map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (ns, port);
            Err("agent networking requires the managed VM".into())
        }
    }
}

/// Namespace to join, or `None` for host (native) execution. Under the managed
/// domain this always pins the startup-validated namespace or fails.
pub fn try_from_bash_config(cfg: &crate::config::BashConfig) -> Result<Option<AgentNs>, String> {
    let cfg = managed_config().unwrap_or(cfg);
    match (
        cfg.namespace_pid_file.as_deref(),
        cfg.namespace_root.as_deref(),
    ) {
        (Some(pid_file), Some(root)) => {
            let home = match cfg.home.as_deref() {
                Some(home) => Some(PathBuf::from(home)),
                None => cfg.user.as_deref().and_then(user_home),
            };
            #[cfg(target_os = "linux")]
            {
                let agent_ids = match cfg.user.as_deref() {
                    Some(user) => {
                        let entry = passwd_entry(user).ok_or("unknown agent identity")?;
                        Some([entry.uid, entry.gid])
                    }
                    None => None,
                };
                pinned(PinKey {
                    pid_file: pid_file.into(),
                    root: root.into(),
                    home,
                    agent_ids,
                })
                .map(Some)
            }
            #[cfg(not(target_os = "linux"))]
            AgentNs::checked(Path::new(pid_file), Path::new(root), home.as_deref()).map(Some)
        }
        (None, None) if managed_config().is_some() => {
            Err("managed execution domain is required; no native fallback".into())
        }
        (None, None) => Ok(None),
        _ => Err("both agent namespace paths are required".into()),
    }
}

pub fn require_from_bash_config(cfg: &crate::config::BashConfig) -> Result<AgentNs, String> {
    try_from_bash_config(cfg)?
        .ok_or_else(|| "agent execution requires the managed VM isolation backend".into())
}

#[cfg(target_os = "linux")]
#[derive(Clone, PartialEq, Eq)]
struct PinKey {
    pid_file: PathBuf,
    root: PathBuf,
    home: Option<PathBuf>,
    agent_ids: Option<[u32; 2]>,
}

#[cfg(target_os = "linux")]
static PINNED: std::sync::Mutex<Option<(PinKey, AgentNs)>> = std::sync::Mutex::new(None);

/// Reuse handles only while the trusted manifest still names the same live
/// (pid, start_time) generation they were pinned from; otherwise re-pin.
#[cfg(target_os = "linux")]
fn pinned(key: PinKey) -> Result<AgentNs, String> {
    let manifest = read_manifest(&key.pid_file, &key.root)?;
    let hit = PINNED.lock().ok().and_then(|slot| {
        slot.as_ref()
            .filter(|(cached, ns)| {
                *cached == key
                    && ns.anchor_pid == manifest.pid
                    && ns.start_time == manifest.start_time
            })
            .map(|(_, ns)| ns.clone())
    });
    if let Some(ns) = hit {
        return Ok(ns);
    }
    let ns = AgentNs::pin(&manifest, &key.root, key.home.as_deref(), key.agent_ids)?;
    if let Ok(mut slot) = PINNED.lock() {
        *slot = Some((key, ns.clone()));
    }
    Ok(ns)
}

/// Trusted manifest naming a currently live anchor process.
#[cfg(target_os = "linux")]
fn read_manifest(pid_file: &Path, root: &Path) -> Result<Manifest, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let manifest_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(pid_file)
        .map_err(|e| format!("cannot open isolation manifest: {e}"))?;
    let metadata = manifest_file.metadata().map_err(|e| e.to_string())?;
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("isolation manifest is not trusted".into());
    }
    let manifest: Manifest = serde_json::from_reader(manifest_file)
        .map_err(|e| format!("invalid isolation manifest: {e}"))?;
    if manifest.version != 1 || !plausible_anchor_pid(manifest.pid) || manifest.root != root {
        return Err("unsupported isolation manifest".into());
    }
    if process_start_time(manifest.pid)? != manifest.start_time {
        return Err("stale isolation manifest".into());
    }
    Ok(manifest)
}

fn plausible_anchor_pid(pid: i32) -> bool {
    pid > 1
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: i32) -> Result<u64, String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|e| e.to_string())?;
    stat.rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .and_then(|field| field.parse().ok())
        .ok_or_else(|| "invalid anchor start time".into())
}

/// `(inside, outside, count)` ranges of a non-empty, well-formed id map.
#[cfg(target_os = "linux")]
fn parse_identity_map(map: &str) -> Result<Vec<[u64; 3]>, String> {
    let mut ranges = Vec::new();
    for line in map.lines() {
        let values: Vec<u64> = line
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| "invalid agent identity map".to_string())?;
        let [inside, outside, count] = values[..] else {
            return Err("invalid agent identity map".into());
        };
        if count == 0 {
            return Err("invalid agent identity map".into());
        }
        outside
            .checked_add(count)
            .ok_or_else(|| "invalid identity range".to_string())?;
        ranges.push([inside, outside, count]);
    }
    if map.trim().is_empty() {
        return Err("empty agent identity map".into());
    }
    Ok(ranges)
}

#[cfg(target_os = "linux")]
fn mapped_root_identity(ranges: &[[u64; 3]]) -> Result<u32, String> {
    let [_, outside, _] = ranges
        .iter()
        .find(|[inside, ..]| *inside == 0)
        .ok_or("worker has no mapped root identity")?;
    (*outside)
        .try_into()
        .map_err(|_| "invalid mapped identity".into())
}

#[cfg(target_os = "linux")]
fn mapping_contains(ranges: &[[u64; 3]], identity: u32) -> bool {
    let identity = u64::from(identity);
    ranges
        .iter()
        .any(|[_, outside, count]| identity >= *outside && identity < outside + count)
}

pub(crate) fn env_assignment(key: &std::ffi::OsStr, value: &std::ffi::OsStr) -> OsString {
    let mut assignment = key.to_os_string();
    assignment.push("=");
    assignment.push(value);
    assignment
}

#[derive(Clone)]
pub(crate) struct PasswdEntry {
    pub uid: u32,
    pub gid: u32,
    pub home: Option<PathBuf>,
}

/// One cached `getent passwd` lookup; failures are not cached.
pub(crate) fn passwd_entry(user: &str) -> Option<PasswdEntry> {
    use std::collections::HashMap;
    use std::sync::{OnceLock, RwLock};
    static CACHE: OnceLock<RwLock<HashMap<String, PasswdEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(hit) = cache.read().ok().and_then(|m| m.get(user).cloned()) {
        return Some(hit);
    }
    let out = std::process::Command::new("/usr/bin/getent")
        .arg("passwd")
        .arg(user)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8(out.stdout).ok()?;
    let fields: Vec<&str> = line.lines().next()?.split(':').collect();
    let entry = PasswdEntry {
        uid: fields.get(2)?.parse().ok()?,
        gid: fields.get(3)?.parse().ok()?,
        home: fields
            .get(5)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from),
    };
    if let Ok(mut m) = cache.write() {
        m.insert(user.to_string(), entry.clone());
    }
    Some(entry)
}

pub(crate) fn user_home(user: &str) -> Option<PathBuf> {
    passwd_entry(user)?.home
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns() -> AgentNs {
        AgentNs::for_test(42, "/data/agentroot/merged", None)
    }

    fn ns_with_home() -> AgentNs {
        AgentNs {
            home: Some(PathBuf::from("/data/workspace")),
            ..ns()
        }
    }

    fn argv(
        ns: &AgentNs,
        command: &str,
        working_dir: Option<&Path>,
        target_env: &[(OsString, OsString)],
    ) -> Vec<String> {
        ns.argv(
            command,
            working_dir,
            target_env,
            AgentNsPrograms {
                nsenter: Path::new("/operator/nsenter"),
                env: Path::new("/operator/env"),
                bash: Path::new("/operator/bash"),
            },
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn identity_maps_never_include_core_and_bind_worker_root_to_agent() {
        let parse = |map| parse_identity_map(map).unwrap();
        assert!(mapping_contains(&parse("0 0 1\n"), 0));
        let agent = parse("0 1001 1\n1 100000 65536\n");
        assert!(!mapping_contains(&agent, 0));
        assert!(mapping_contains(&agent, 165535));
        assert!(!mapping_contains(&agent, 165536));
        assert_eq!(mapped_root_identity(&agent).unwrap(), 1001);
        assert!(mapped_root_identity(&parse("1 100000 65536\n")).is_err());
        for invalid in [
            "",
            "bad",
            "0 0 0",
            "0 0",
            "0 0 1 1",
            "0 0 18446744073709551615\n1 10 18446744073709551615",
        ] {
            assert!(parse_identity_map(invalid).is_err());
        }
    }

    #[test]
    fn reused_pid_with_new_start_time_is_a_different_domain() {
        let first = ns();
        let second = AgentNs {
            start_time: 1,
            ..first.clone()
        };
        assert_ne!(first, second);
    }

    #[test]
    fn argv_joins_both_namespaces_and_becomes_inner_root() {
        let argv = argv(&ns(), "echo hi", None, &[]);
        assert_eq!(argv[0], "/operator/nsenter");
        let sep = argv.iter().position(|a| a == "--").unwrap();
        let user = argv.iter().position(|a| a == "--user=/proc/42/ns/user");
        let mount = argv.iter().position(|a| a == "--mount=/proc/42/ns/mnt");
        assert!(user.is_some_and(|i| i < sep), "--user must precede --");
        assert!(mount.is_some_and(|i| i < sep), "--mount must precede --");
        let ipc = argv.iter().position(|a| a == "--ipc=/proc/42/ns/ipc");
        assert!(ipc.is_some_and(|i| i < sep), "--ipc must precede --");
        let setuid = argv.iter().position(|a| a == "--setuid").unwrap();
        assert_eq!(argv[setuid + 1], "0");
        let setgid = argv.iter().position(|a| a == "--setgid").unwrap();
        assert_eq!(argv[setgid + 1], "0");
    }

    #[test]
    fn argv_uses_operator_launchers_across_chroot() {
        let argv = argv(&ns(), "echo hi", None, &[]);
        let chroot = argv
            .iter()
            .position(|a| a == "--root=/data/agentroot/merged")
            .unwrap();
        assert!(argv.contains(&"--wd=/data/agentroot/merged".into()));
        assert!(!argv.contains(&"--fork".into()));
        assert!(!argv.contains(&"--no-fork".into()));
        let env = argv.iter().position(|a| a == "/operator/env").unwrap();
        let bash = argv.iter().position(|a| a == "/operator/bash").unwrap();
        assert!(chroot < env && env < bash);
        assert_eq!(argv[bash + 1], "-c");
        assert_eq!(argv[bash + 2], "echo hi");
    }

    #[test]
    fn working_dir_is_applied_inside_the_chroot() {
        let argv = argv(&ns(), "pwd", Some(Path::new("/data/workspace/a1")), &[]);
        let chdir = argv
            .iter()
            .position(|a| a == "--chdir=/data/workspace/a1")
            .expect("workdir must ride as env --chdir");
        let chroot = argv.iter().position(|a| a.starts_with("--root=")).unwrap();
        assert!(chroot < chdir, "chdir must resolve inside the new root");
    }

    #[test]
    fn target_environment_is_applied_after_chroot() {
        let target_env = [
            (OsString::from("HOME"), OsString::from("/data/workspace")),
            (
                OsString::from("PATH"),
                OsString::from("/data/workspace/bin:/bin"),
            ),
        ];
        let argv = argv(&ns_with_home(), "git push", None, &target_env);
        let chroot = argv.iter().position(|a| a.starts_with("--root=")).unwrap();
        let home = argv
            .iter()
            .position(|a| a == "HOME=/data/workspace")
            .unwrap();
        let path = argv
            .iter()
            .position(|a| a == "PATH=/data/workspace/bin:/bin")
            .unwrap();
        let bash = argv.iter().position(|a| a == "/operator/bash").unwrap();
        assert!(chroot < home && home < path && path < bash);
    }

    #[test]
    fn command_is_one_argv_entry_so_shell_metachars_survive() {
        let argv = argv(&ns(), "echo 'a b' && ls | wc -l", None, &[]);
        assert!(argv.contains(&"echo 'a b' && ls | wc -l".to_string()));
    }

    #[test]
    fn load_rejects_a_stale_or_bogus_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/data/agentroot/merged");

        let missing = dir.path().join("absent.pid");
        assert_eq!(AgentNs::load(&missing, root, None), None);

        let junk = dir.path().join("junk.pid");
        std::fs::write(&junk, "not-a-pid").unwrap();
        assert_eq!(AgentNs::load(&junk, root, None), None);

        for bogus in ["1", "0", "-1"] {
            let path = dir.path().join(format!("{bogus}.pid"));
            std::fs::write(&path, bogus).unwrap();
            assert_eq!(AgentNs::load(&path, root, None), None, "pid {bogus}");
        }

        // A syntactically valid but dead pid must not yield a namespace.
        let dead = dir.path().join("dead.pid");
        std::fs::write(&dead, "4194304").unwrap();
        assert_eq!(AgentNs::load(&dead, root, None), None);
    }

    #[test]
    fn only_forked_child_pids_are_plausible_anchors() {
        // Pinned separately from `load`: pid 1 is live and in another userns, so
        // the liveness checks pass it and only this bound rejects it.
        assert!(!plausible_anchor_pid(1), "pid 1 is the supervisor");
        assert!(!plausible_anchor_pid(0));
        assert!(!plausible_anchor_pid(-1));
        assert!(plausible_anchor_pid(2));
    }

    #[test]
    fn try_from_bash_config_needs_both_namespace_paths() {
        let mut cfg = crate::config::BashConfig::default();
        assert_eq!(try_from_bash_config(&cfg), Ok(None));
        // Half-configured is a typo, not an opt-out: it must not be mistaken
        // for "namespace never requested".
        cfg.namespace_pid_file = Some("/nonexistent/anchor.pid".into());
        assert!(try_from_bash_config(&cfg).is_err(), "root alone is missing");
        cfg.namespace_pid_file = None;
        cfg.namespace_root = Some("/data/agentroot/merged".into());
        assert!(
            try_from_bash_config(&cfg).is_err(),
            "pid file alone is missing"
        );
        cfg.namespace_pid_file = Some("/nonexistent/anchor.pid".into());
        assert!(
            try_from_bash_config(&cfg).is_err(),
            "no anchor, no fallback"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_home_reads_the_passwd_database() {
        // `root` is the one account guaranteed present wherever this runs; a
        // silently-None resolver would strip HOME from every namespaced command.
        assert_eq!(user_home("root"), Some(PathBuf::from("/root")));
        assert_eq!(user_home("nosuchuser-saturn"), None);
        let root = passwd_entry("root").unwrap();
        assert_eq!((root.uid, root.gid), (0, 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pin_cache_serves_only_the_live_manifest_generation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from("/data/agentroot/merged");
        let key = PinKey {
            pid_file: dir.path().join("anchor.json"),
            root: root.clone(),
            home: None,
            agent_ids: Some([1001, 1001]),
        };
        let write = |pid: i32, start_time: u64| {
            let body = serde_json::json!({
                "version": 1, "pid": pid, "start_time": start_time, "root": root,
            });
            std::fs::write(&key.pid_file, body.to_string()).unwrap();
            std::fs::set_permissions(&key.pid_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        };
        let seed = |pid: i32, start_time: u64| {
            let ns = AgentNs {
                start_time,
                ..AgentNs::for_test(pid, "/data/agentroot/merged", None)
            };
            *PINNED.lock().unwrap() = Some((key.clone(), ns.clone()));
            ns
        };
        // Our own process shares core namespaces, so any real pin must fail:
        // success below can only come from the cache.
        let own = std::process::id() as i32;
        let own_start = process_start_time(own).unwrap();
        write(own, own_start);
        let cached = seed(own, own_start);
        assert_eq!(pinned(key.clone()), Ok(cached.clone()));
        assert_eq!(pinned(key.clone()), Ok(cached));

        let other_key = PinKey {
            agent_ids: Some([1002, 1002]),
            ..key.clone()
        };
        assert!(pinned(other_key).is_err(), "identity is part of the key");

        seed(own, own_start + 1);
        assert!(pinned(key.clone()).is_err(), "new start_time must re-pin");

        seed(own, own_start);
        write(own, own_start + 1);
        let stale = pinned(key.clone()).unwrap_err();
        assert!(stale.contains("stale"), "{stale}");

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id() as i32;
        write(child_pid, process_start_time(child_pid).unwrap());
        let restarted = pinned(key.clone());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(restarted.is_err(), "rewritten manifest must re-pin");
    }

    #[test]
    fn load_rejects_a_pid_sharing_our_own_user_namespace() {
        // Our own pid stands in for a recycled one: same userns as the reader,
        // so it cannot be the anchor and must not be joined.
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("ns.pid");
        std::fs::write(&pid_file, format!("{}\n", std::process::id())).unwrap();
        assert_eq!(
            AgentNs::load(&pid_file, Path::new("/data/agentroot/merged"), None),
            None
        );
    }

    fn startup(managed_vm: bool, native: bool) -> crate::Config {
        let mut config = crate::Config::default();
        config.selfhost.managed_vm = managed_vm;
        config.selfhost.native = native;
        config.selfhost.operator_token = Some("o".repeat(32));
        config
    }

    #[tokio::test]
    async fn startup_guard_accepts_explicit_native_with_operator_capability() {
        let domain = resolve_exec_domain(&startup(false, true), false).await;
        assert!(matches!(domain, Ok(ExecDomain::Native)), "{domain:?}");

        let mut tokenless = startup(false, true);
        tokenless.selfhost.operator_token = Some("short".into());
        assert!(resolve_exec_domain(&tokenless, false).await.is_err());
    }

    async fn approval_pool(mode: Option<crate::approval::Mode>) -> sqlx::SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        if let Some(mode) = mode {
            let rules = crate::approval::load_rules(&pool).await.unwrap();
            crate::approval::save_settings(&pool, mode, &rules, None)
                .await
                .unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn native_startup_refuses_approval_off_and_names_the_override() {
        let pool = approval_pool(Some(crate::approval::Mode::Off)).await;
        let error = check_native_approval(&pool, &startup(false, true), true)
            .await
            .unwrap_err();
        assert!(
            error.contains("selfhost.allow_unapproved_native"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn native_startup_with_override_boots_with_approval_off() {
        let pool = approval_pool(Some(crate::approval::Mode::Off)).await;
        let mut config = startup(false, true);
        config.selfhost.allow_unapproved_native = true;
        assert_eq!(check_native_approval(&pool, &config, true).await, Ok(()));
    }

    #[tokio::test]
    async fn fresh_native_database_defaults_to_auto_and_boots() {
        let pool = approval_pool(None).await;
        let config = startup(false, true);
        assert_eq!(
            crate::approval::effective_mode(&pool, &config).await,
            crate::approval::Mode::Auto
        );
        assert_eq!(check_native_approval(&pool, &config, true).await, Ok(()));
    }

    #[tokio::test]
    async fn managed_startup_ignores_approval_off() {
        let pool = approval_pool(Some(crate::approval::Mode::Off)).await;
        let config = startup(true, false);
        assert_eq!(check_native_approval(&pool, &config, false).await, Ok(()));
        assert_eq!(
            crate::approval::effective_mode(&pool, &config).await,
            crate::approval::Mode::Off
        );
    }

    #[test]
    fn native_settings_refuse_off_but_accept_auto() {
        use crate::approval::Mode;
        let mut config = startup(false, true);
        assert!(native_off_refusal(true, &config, Mode::Off).is_some());
        assert!(native_off_refusal(true, &config, Mode::Auto).is_none());
        assert!(native_off_refusal(false, &config, Mode::Off).is_none());
        config.selfhost.allow_unapproved_native = true;
        assert!(native_off_refusal(true, &config, Mode::Off).is_none());
    }

    #[tokio::test]
    async fn startup_guard_refuses_when_no_domain_is_chosen() {
        let error = resolve_exec_domain(&startup(false, false), false)
            .await
            .unwrap_err();
        assert!(error.contains("selfhost.native"), "{error}");
    }

    #[tokio::test]
    async fn invalid_managed_domain_fails_closed_instead_of_running_native() {
        let mut missing_paths = startup(true, false);
        let error = resolve_exec_domain(&missing_paths, false)
            .await
            .unwrap_err();
        assert!(error.contains("managed VM"), "{error}");
        assert!(resolve_exec_domain(&startup(false, false), true)
            .await
            .is_err());

        let dir = tempfile::tempdir().unwrap();
        missing_paths.tools.bash.namespace_pid_file =
            Some(dir.path().join("absent.pid").to_string_lossy().into_owned());
        missing_paths.tools.bash.namespace_root = Some("/data/agentroot/merged".into());
        assert!(resolve_exec_domain(&missing_paths, false).await.is_err());
    }

    #[tokio::test]
    async fn native_refuses_managed_and_isolation_settings() {
        for hosted_vm in [false, true] {
            let config = startup(!hosted_vm, true);
            let error = resolve_exec_domain(&config, hosted_vm).await.unwrap_err();
            assert!(error.contains("conflicts with the managed VM"), "{error}");
        }
        type Set = fn(&mut crate::config::BashConfig);
        let isolation: [Set; 4] = [
            |bash| bash.user = Some("agent".into()),
            |bash| bash.home = Some("/home/agent".into()),
            |bash| bash.namespace_root = Some("/data/agentroot/merged".into()),
            |bash| bash.namespace_pid_file = Some("/run/agent-ns.pid".into()),
        ];
        for set in isolation {
            let mut config = startup(false, true);
            set(&mut config.tools.bash);
            let error = resolve_exec_domain(&config, false).await.unwrap_err();
            assert!(
                error.contains("remove tools.bash isolation keys"),
                "{error}"
            );
        }
    }
}
