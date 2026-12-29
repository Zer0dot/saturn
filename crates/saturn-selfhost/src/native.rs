//! Native backend: Saturn's processes run directly on the host as this user.
//!
//! The detached supervisor starts Default and watches its registry for
//! additional runtime/viz pairs. `down` stops all owned sessions.

mod canvases;
mod session;

use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::bundles;
use crate::config::Config;
use crate::health;
use crate::secrets::Secrets;

/// Exit code Saturn uses to ask for an in-place restart after a canvas import.
const IMPORT_RESTART_CODE: i32 = 75;
const DEFAULT_API_PORT: u16 = 3000;
const DEFAULT_VIZ_PORT: u16 = 3100;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(600);
const HEALTH_INTERVAL: Duration = Duration::from_millis(500);
const MODE_FILE: &str = "launcher-mode";
pub const BUNDLE_ENV: &str = "SATURN_NATIVE_BUNDLE";

/// Which backend a command acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Vm,
    Native,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Vm => "vm",
            Mode::Native => "native",
        }
    }

    fn parse(raw: &str) -> Result<Mode> {
        match raw.trim() {
            "vm" => Ok(Mode::Vm),
            "native" => Ok(Mode::Native),
            other => bail!("SATURN_MODE={other:?} is not a mode; use vm or native"),
        }
    }
}

/// Where a [`Mode`] came from; only env choices are never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Flag,
    Env,
    Persisted,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub mode: Mode,
    pub source: Source,
    has_vm_data: bool,
}

/// Whether a command must enter the VM's user namespace; native state is
/// plain host files and some hosts forbid unprivileged user namespaces.
pub fn needs_userns(choice: Option<&Choice>) -> bool {
    choice.is_none_or(|c| c.mode == Mode::Vm || c.has_vm_data)
}

impl Choice {
    /// Whether `up` records this mode for later bare commands.
    pub fn persists(&self) -> bool {
        self.source != Source::Env
    }

    /// An existing VM install never silently switches to an empty native
    /// canvas: only `--native` (or a mode it persisted) opts in.
    pub fn check_up(&self) -> Result<()> {
        if self.mode == Mode::Native && self.has_vm_data && self.source == Source::Env {
            bail!(
                "this install keeps its canvas in the microVM data image; native mode has \
                 separate state and would not show it. Use --vm, or pass --native to start \
                 a separate native canvas (the VM data stays on the VM)."
            );
        }
        Ok(())
    }
}

/// `--vm`/`--native`, then `SATURN_MODE`, then the mode the last `up`
/// recorded, then `vm` for an install that already holds a VM data image,
/// else native.
pub fn resolve_mode(
    flag: Option<Mode>,
    env: Option<&str>,
    persisted: Option<Mode>,
    has_vm_data: bool,
) -> Result<Choice> {
    let (mode, source) = if let Some(mode) = flag {
        (mode, Source::Flag)
    } else if let Some(raw) = env.filter(|raw| !raw.trim().is_empty()) {
        (Mode::parse(raw)?, Source::Env)
    } else if let Some(mode) = persisted {
        (mode, Source::Persisted)
    } else if has_vm_data {
        (Mode::Vm, Source::Default)
    } else {
        (Mode::Native, Source::Default)
    };
    Ok(Choice {
        mode,
        source,
        has_vm_data,
    })
}

/// The mode for this invocation, from the real environment and data dir.
pub fn mode_for(cfg: &Config, flag: Option<Mode>) -> Result<Choice> {
    resolve_mode(
        flag,
        std::env::var("SATURN_MODE").ok().as_deref(),
        persisted_mode(&cfg.data_dir),
        has_vm_data(&cfg.data_dir),
    )
}

pub fn persisted_mode(data_dir: &Path) -> Option<Mode> {
    let raw = fs::read_to_string(data_dir.join(MODE_FILE)).ok()?;
    Mode::parse(&raw).ok()
}

pub fn persist_mode(data_dir: &Path, mode: Mode) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;
    crate::fsutil::write_private_atomic(&data_dir.join(MODE_FILE), mode.as_str().as_bytes())
}

fn has_vm_data(data_dir: &Path) -> bool {
    ["data.img", "data-locked.img"]
        .iter()
        .any(|name| data_dir.join(name).exists())
}

/// Native-only knobs, resolved from `SATURN_NATIVE_*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConfig {
    pub bundle: Option<PathBuf>,
    pub api_port: u16,
    pub viz_port: u16,
}

impl NativeConfig {
    pub fn from_env() -> Result<NativeConfig> {
        NativeConfig::resolve(|k| std::env::var(k).ok())
    }

    pub fn resolve(get: impl Fn(&str) -> Option<String>) -> Result<NativeConfig> {
        let port = |key: &str, default: u16| -> Result<u16> {
            match get(key) {
                None => Ok(default),
                Some(raw) => match raw.parse::<u16>() {
                    Ok(0) | Err(_) => bail!("{key}={raw:?} must be a port in 1-65535"),
                    Ok(p) => Ok(p),
                },
            }
        };
        Ok(NativeConfig {
            bundle: get(BUNDLE_ENV).filter(|v| !v.is_empty()).map(PathBuf::from),
            api_port: port("SATURN_NATIVE_API_PORT", DEFAULT_API_PORT)?,
            viz_port: port("SATURN_NATIVE_VIZ_PORT", DEFAULT_VIZ_PORT)?,
        })
    }

    fn validate(&self, app_port: u16) -> Result<()> {
        if self.api_port == self.viz_port || self.api_port == app_port || self.viz_port == app_port
        {
            bail!(
                "native ports must differ: app {app_port}, api {} (SATURN_NATIVE_API_PORT), \
                 viz {} (SATURN_NATIVE_VIZ_PORT)",
                self.api_port,
                self.viz_port
            );
        }
        Ok(())
    }
}

/// A validated native bundle: `bin/{saturn,saturn-app-server,caddy}`, the
/// static client in `web/`, and the runtime config template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub root: PathBuf,
}

impl Bundle {
    pub fn open(dir: &Path) -> Result<Bundle> {
        let root = dir
            .canonicalize()
            .with_context(|| format!("native bundle {} does not exist", dir.display()))?;
        anyhow::ensure!(
            root.is_dir(),
            "native bundle {} is not a directory",
            root.display()
        );
        let bundle = Bundle { root };
        for bin in [bundle.saturn(), bundle.app_server(), bundle.caddy()] {
            let executable = fs::metadata(&bin)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            anyhow::ensure!(
                executable,
                "bundle {} is missing executable {}",
                bundle.root.display(),
                bin.strip_prefix(&bundle.root).unwrap_or(&bin).display()
            );
        }
        for (path, what) in [
            (bundle.web().join("index.html"), "web/index.html"),
            (bundle.config_template(), "saturn.native.toml"),
        ] {
            anyhow::ensure!(
                path.is_file(),
                "bundle {} is missing {what}",
                bundle.root.display()
            );
        }
        Ok(bundle)
    }

    pub fn saturn(&self) -> PathBuf {
        self.root.join("bin/saturn")
    }
    pub fn app_server(&self) -> PathBuf {
        self.root.join("bin/saturn-app-server")
    }
    pub fn caddy(&self) -> PathBuf {
        self.root.join("bin/caddy")
    }
    pub fn web(&self) -> PathBuf {
        self.root.join("web")
    }
    pub fn config_template(&self) -> PathBuf {
        self.root.join("saturn.native.toml")
    }
}

/// Native state under `<data dir>/native`, separate from the VM's data image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    pub fn new(data_dir: &Path) -> Layout {
        Layout {
            root: data_dir.join("native"),
        }
    }
    pub fn state(&self) -> PathBuf {
        self.root.join("state")
    }
    pub fn uploads(&self) -> PathBuf {
        self.root.join("uploads")
    }
    pub fn skills(&self) -> PathBuf {
        self.root.join("skills")
    }
    pub fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }
    pub fn bundles(&self) -> PathBuf {
        self.root.join("bundle")
    }
    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn log_file(&self) -> PathBuf {
        self.logs().join("native.log")
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("saturn.toml")
    }
    pub fn caddyfile(&self) -> PathBuf {
        self.root.join("Caddyfile")
    }
    fn caddy_home(&self) -> PathBuf {
        self.root.join("caddy")
    }

    pub fn create(&self) -> Result<()> {
        let ws = self.workspace();
        for dir in [
            self.root.clone(),
            self.state(),
            self.uploads(),
            self.skills(),
            ws.join("agents"),
            ws.join("shared"),
            self.logs().join("runtime"),
            self.caddy_home(),
        ] {
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        for private in [self.root.clone(), self.state()] {
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("restricting {}", private.display()))?;
        }
        Ok(())
    }

    fn path(&self, path: PathBuf) -> Result<String> {
        path.into_os_string()
            .into_string()
            .map_err(|p| anyhow::anyhow!("native path {p:?} is not UTF-8"))
    }
}

/// Addresses Caddy binds for the app port: loopback always, plus `bind`.
fn app_binds(bind: Ipv4Addr) -> Vec<Ipv4Addr> {
    if bind.is_unspecified() || bind == Ipv4Addr::LOCALHOST {
        vec![bind]
    } else {
        vec![Ipv4Addr::LOCALHOST, bind]
    }
}

pub fn caddyfile(
    port: u16,
    bind: Ipv4Addr,
    api_port: u16,
    viz_port: u16,
    router_port: u16,
    web: &Path,
) -> Result<String> {
    let web = web
        .to_str()
        .filter(|w| !w.chars().any(|c| c.is_control() || "\"\\{}`".contains(c)))
        .with_context(|| format!("bundle web path {} is not Caddyfile-safe", web.display()))?;
    let binds = app_binds(bind)
        .iter()
        .map(Ipv4Addr::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!(
        "{{\n\tadmin off\n\tauto_https off\n}}\n\n\
         http://*.localhost:{port} {{\n\
         \tbind {binds}\n\
         \treverse_proxy 127.0.0.1:{api_port} {{\n\t\tflush_interval -1\n\t}}\n}}\n\n\
         :{port} {{\n\
         \tbind {binds}\n\n\
         \thandle /health {{\n\t\treverse_proxy 127.0.0.1:{api_port}\n\t}}\n\n\
         \t@canvas path_regexp ^/c/[^/]+/(api/|webhooks/|health$)\n\thandle @canvas {{\n\t\treverse_proxy 127.0.0.1:{router_port} {{\n\
         \t\t\tflush_interval -1\n\t\t}}\n\t}}\n\n\
         \thandle /api/* {{\n\t\treverse_proxy 127.0.0.1:{api_port} {{\n\
         \t\t\tflush_interval -1\n\t\t}}\n\t}}\n\n\
         \thandle /api/v1/ws {{\n\t\treverse_proxy 127.0.0.1:{viz_port}\n\t}}\n\n\
         \thandle {{\n\
         \t\troot * \"{web}\"\n\
         \t\ttry_files {{path}} /index.html\n\
         \t\tfile_server {{\n\t\t\tprecompressed gzip br\n\t\t}}\n\
         \t\t@wasm path *.wasm\n\
         \t\theader @wasm Content-Type application/wasm\n\
         \t}}\n}}\n"
    ))
}

/// The bundle template with the launcher's absolute `protected_paths` spliced
/// into its single `protected_paths =` line, plus the launcher-owned
/// `[workspace]` table. Lists go in TOML: the runtime's env loader drops them.
pub fn runtime_config(
    template: &str,
    mounts: &[crate::runtime::Mount],
    protected: &[PathBuf],
) -> Result<String> {
    if template
        .lines()
        .any(|l| l.trim_start().starts_with("[workspace"))
    {
        bail!("bundle saturn.native.toml must not define [workspace]; the launcher owns it");
    }
    let slots = template
        .lines()
        .filter(|l| l.trim_start().starts_with("protected_paths"))
        .count();
    anyhow::ensure!(
        slots == 1,
        "bundle saturn.native.toml must have exactly one protected_paths line under [tools]"
    );
    let protected = toml_list(protected.iter().map(PathBuf::as_path))?;
    let dirs = toml_list(mounts.iter().map(|m| m.host.as_path()))?;
    let mut out = String::new();
    for line in template.trim_end().lines() {
        if line.trim_start().starts_with("protected_paths") {
            out.push_str(&format!("protected_paths = [{protected}]"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "\n[workspace]\nenabled = true\nmount_dirs = [{dirs}]\n"
    ));
    Ok(out)
}

fn toml_list<'a>(paths: impl Iterator<Item = &'a Path>) -> Result<String> {
    Ok(paths
        .map(|p| {
            p.to_str()
                .map(toml_string)
                .with_context(|| format!("path {} is not UTF-8", p.display()))
        })
        .collect::<Result<Vec<_>>>()?
        .join(", "))
}

fn toml_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for c in raw.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Mount note in host paths: native agents reach host files directly.
fn native_mounts_note(cfg: &Config) -> Option<String> {
    if cfg.mounts.is_empty() {
        return None;
    }
    let list = cfg
        .mounts
        .iter()
        .map(|m| format!("{} (read-write)", m.host.display()))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "The operator pointed you at these host directories: {list}. \
         You can read and write them directly at those absolute paths."
    ))
}

/// Env for the `saturn` process, on top of the inherited non-Saturn env.
pub fn runtime_env(
    cfg: &Config,
    ncfg: &NativeConfig,
    layout: &Layout,
    secrets_file: &Path,
) -> Result<Vec<(String, String)>> {
    let mut env: Vec<(String, String)> = vec![
        ("SATURN_SELFHOST__NATIVE".into(), "true".into()),
        (
            "SATURN_SELFHOST__SECRETS_FILE".into(),
            layout.path(secrets_file.to_path_buf())?,
        ),
    ];
    let ws = layout.path(layout.workspace())?;
    for (k, v) in [
        ("SATURN_API__HOST", "127.0.0.1".to_string()),
        ("SATURN_API__PORT", ncfg.api_port.to_string()),
        (
            "SATURN_DATABASE__PATH",
            layout.path(layout.state().join("saturn.db"))?,
        ),
        (
            "SATURN_DATABASE__VIZ_PATH",
            layout.path(layout.state().join("viz.db"))?,
        ),
        ("SATURN_UPLOADS__DIR", layout.path(layout.uploads())?),
        ("SATURN_SKILLS__DIR", layout.path(layout.skills())?),
        ("SATURN_WORKSPACE__ROOT", ws.clone()),
        ("SATURN_TOOLS__BASH__WORKING_DIR", ws),
    ] {
        env.push((k.into(), v));
    }
    if let Some(note) = native_mounts_note(cfg) {
        env.push(("SATURN_WORKSPACE__MOUNTS_NOTE".into(), note));
    }
    env.push((
        "SATURN_LOGGING__DIR".into(),
        layout.path(layout.logs().join("runtime"))?,
    ));
    crate::commands::push_runtime_knobs(cfg, &mut env);
    Ok(env)
}

/// One supervised child.
#[derive(Debug, Clone)]
pub struct Launch {
    pub name: &'static str,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Written 0600 before each start; the child reads and deletes it.
    pub secrets: Option<(PathBuf, String)>,
}

/// Everything the supervisor needs, resolved before it forks.
#[derive(Debug, Clone)]
pub struct Plan {
    pub cwd: PathBuf,
    pub log: PathBuf,
    /// Started in order; the last one is `saturn`, the only restartable child.
    pub children: Vec<Launch>,
}

pub fn plan(
    cfg: &Config,
    ncfg: &NativeConfig,
    bundle: &Bundle,
    layout: &Layout,
    secrets: &Secrets,
) -> Result<Plan> {
    let mut viz_env = vec![
        (
            "VIZ_SERVER_BIND".to_string(),
            format!("127.0.0.1:{}", ncfg.viz_port),
        ),
        (
            "VIZ_RUNTIME_API".to_string(),
            format!("http://127.0.0.1:{}/api/v1", ncfg.api_port),
        ),
        (
            "VIZ_DB_PATH".to_string(),
            layout.path(layout.state().join("viz.db"))?,
        ),
    ];
    if let Some(rl) = &cfg.rust_log {
        viz_env.push(("RUST_LOG".into(), rl.clone()));
    }
    let secrets_path = secrets_file(cfg);
    let caddy_home = layout.caddy_home();
    Ok(Plan {
        cwd: layout.root.clone(),
        log: layout.log_file(),
        children: vec![
            Launch {
                name: "saturn-app-server",
                program: bundle.app_server(),
                args: vec![],
                env: viz_env,
                secrets: None,
            },
            Launch {
                name: "caddy",
                program: bundle.caddy(),
                args: vec![
                    "run".into(),
                    "--config".into(),
                    layout.path(layout.caddyfile())?,
                    "--adapter".into(),
                    "caddyfile".into(),
                ],
                env: vec![
                    (
                        "XDG_CONFIG_HOME".into(),
                        layout.path(caddy_home.join("config"))?,
                    ),
                    (
                        "XDG_DATA_HOME".into(),
                        layout.path(caddy_home.join("data"))?,
                    ),
                ],
                secrets: None,
            },
            Launch {
                name: "saturn",
                program: bundle.saturn(),
                args: vec![],
                env: runtime_env(cfg, ncfg, layout, &secrets_path)?,
                secrets: Some((secrets_path.clone(), secrets_body(secrets))),
            },
        ],
    })
}

/// Hand-off file for the runtime's secrets, on the private run dir.
pub fn secrets_file(cfg: &Config) -> PathBuf {
    cfg.run_dir.join("native-secrets.env")
}

fn secrets_body(secrets: &Secrets) -> String {
    secrets
        .as_env()
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect()
}

pub fn pid_file(cfg: &Config) -> PathBuf {
    cfg.run_dir.join("native.pid")
}

pub fn is_running(cfg: &Config) -> bool {
    crate::proc::running_pid(&pid_file(cfg)).is_some()
}

/// Processes left in a recorded native session whose supervisor is gone.
pub fn orphans(cfg: &Config) -> Vec<i32> {
    let pid_file = pid_file(cfg);
    if crate::proc::running_pid(&pid_file).is_some() {
        return Vec::new();
    }
    let mut members = match crate::proc::read_entry(&pid_file) {
        Some((sid, start)) => crate::proc::session_members(sid, start),
        None => Vec::new(),
    };
    members.extend(session::orphans(cfg, false).unwrap_or_default());
    members
}

/// Whether any part of a native stack, supervised or orphaned, is alive.
pub fn has_live_stack(cfg: &Config) -> bool {
    is_running(cfg) || !orphans(cfg).is_empty()
}

/// Exclusive `up` lock shared by both backends; `None` when another holder
/// (a starting `up`, or a running stack that inherited it) has it.
pub fn try_lock(run_dir: &Path) -> Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;
    fs::create_dir_all(run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let path = run_dir.join("launcher.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: flock on a descriptor we own; no memory effects.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(None);
    }
    Err(err).with_context(|| format!("locking {}", path.display()))
}

/// Take the `up` lock, recording this launcher as its owner; `None` when a
/// running stack holds it. A busy lock with neither a running stack nor a live
/// owning `up` belongs to a stack still exiting, so wait for its release.
pub fn up_lock(
    run_dir: &Path,
    running: impl Fn() -> bool,
    timeout: Duration,
) -> Result<Option<fs::File>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(mut file) = try_lock(run_dir)? {
            record_owner(&mut file)?;
            return Ok(Some(file));
        }
        if running() {
            return Ok(None);
        }
        if lock_owner(run_dir).is_some() {
            bail!("another `saturn up` is already starting Saturn");
        }
        if Instant::now() >= deadline {
            bail!(
                "a stopped Saturn process ({}) still holds launcher.lock — retry once it exits",
                describe_holders(run_dir)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// After `down`, wait for every inheritor to drop the lock; false on timeout.
pub fn await_lock_release(run_dir: &Path, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if try_lock(run_dir)?.is_some() {
            return Ok(true);
        }
        if lock_owner(run_dir).is_some() || Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn record_owner(file: &mut fs::File) -> Result<()> {
    use std::io::{Seek, Write};
    let pid = std::process::id() as i32;
    let start = crate::proc::start_time(pid).unwrap_or(0);
    file.set_len(0)?;
    file.rewind()?;
    writeln!(file, "{pid} {start}").context("recording the launcher.lock owner")
}

/// The live `up` process recorded as the lock owner, if any.
fn lock_owner(run_dir: &Path) -> Option<i32> {
    let text = fs::read_to_string(run_dir.join("launcher.lock")).ok()?;
    let (pid, start) = text.trim().split_once(' ')?;
    let (pid, start): (i32, u64) = (pid.parse().ok()?, start.parse().ok()?);
    let same = start == 0 || crate::proc::start_time(pid) == Some(start);
    (crate::proc::is_alive(pid) && same).then_some(pid)
}

pub fn describe_holders(run_dir: &Path) -> String {
    let path = run_dir.join("launcher.lock");
    let holders = crate::proc::fd_holders(&path.canonicalize().unwrap_or(path));
    if holders.is_empty() {
        return "unknown pid".into();
    }
    let pids: Vec<String> = holders.iter().map(|p| p.to_string()).collect();
    format!("pid {}", pids.join(", "))
}

/// Outcome of [`precheck`].
pub enum Precheck {
    Proceed(Box<(NativeConfig, Bundle)>),
    AlreadyRunning,
}

/// Validate before the browser fork: bundle, ports, and no other backend up.
pub fn precheck(cfg: &Config) -> Result<Precheck> {
    if is_running(cfg) {
        println!("already running (native) → {}", cfg.app_url());
        return Ok(Precheck::AlreadyRunning);
    }
    let orphans = orphans(cfg);
    if !orphans.is_empty() {
        bail!(
            "a previous native stack is still running without its supervisor \
             (pids {orphans:?}) — run `saturn down` first"
        );
    }
    if crate::commands::vm_running(cfg) {
        bail!("the microVM backend is running — stop it with `saturn down` first");
    }
    let ncfg = NativeConfig::from_env()?;
    ncfg.validate(cfg.port)?;
    if let Some(m) = cfg.mounts.iter().find(|m| !m.writable) {
        bail!(
            "native mode cannot make {} read-only for agents; drop :ro or use --vm",
            m.host.display()
        );
    }
    let mut probes: Vec<(Ipv4Addr, u16, &str)> = crate::commands::precheck_probe_addrs(cfg)
        .into_iter()
        .map(|b| (b, cfg.port, "--port"))
        .collect();
    probes.push((Ipv4Addr::LOCALHOST, ncfg.api_port, "SATURN_NATIVE_API_PORT"));
    probes.push((Ipv4Addr::LOCALHOST, ncfg.viz_port, "SATURN_NATIVE_VIZ_PORT"));
    for (bind, port, knob) in probes {
        match health::port_in_use(bind, port) {
            health::PortProbe::Free => {}
            health::PortProbe::Busy => bail!(
                "port {port} is already held on {bind} — stop that process or pick \
                 another port with {knob}"
            ),
            health::PortProbe::Privileged => {
                bail!("port {port} needs root on this host; pick one above 1023 with {knob}")
            }
            health::PortProbe::Unassignable => {
                bail!("address {bind} is not assigned to this host (SATURN_BIND / --bind)")
            }
        }
    }
    let bundle = resolve_bundle(cfg, &ncfg)?;
    Ok(Precheck::Proceed(Box::new((ncfg, bundle))))
}

fn bundle_source(ncfg: &NativeConfig) -> bundles::Source {
    bundles::source(
        ncfg.bundle.as_deref(),
        crate::selfupdate::is_release_install(),
        env!("SATURN_VERSION"),
    )
}

/// `SATURN_NATIVE_BUNDLE`, else this release's installed bundle, fetched
/// on first use.
fn resolve_bundle(cfg: &Config, ncfg: &NativeConfig) -> Result<Bundle> {
    match bundle_source(ncfg) {
        bundles::Source::Env(dir) => {
            Bundle::open(&dir).with_context(|| format!("{BUNDLE_ENV}={}", dir.display()))
        }
        bundles::Source::Release(version) => {
            let fetch = bundles::release_fetch(&version);
            bundles::ensure(
                &Layout::new(&cfg.data_dir).bundles(),
                &version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                &fetch,
                true,
            )
        }
        bundles::Source::Dev => Err(bundles::dev_error()),
    }
}

/// Protected from agent file tools: launcher secrets, run dir, state, logs,
/// Caddy's keys and any microVM data image left beside the native tree.
fn protected_paths(cfg: &Config, layout: &Layout) -> Vec<PathBuf> {
    let mut paths = vec![
        layout.state(),
        layout.skills(),
        layout.config(),
        layout.caddyfile(),
        layout.bundles(),
        layout.logs(),
        layout.caddy_home(),
        cfg.data_image(),
        cfg.data_dir.join("data-locked.img"),
        cfg.data_dir.join(MODE_FILE),
        cfg.run_dir.clone(),
    ];
    paths.extend(cfg.secrets_file.parent().map(Path::to_path_buf));
    paths
}

/// Lay out state, write configs, fork the supervisor, and wait for health.
pub fn up(
    cfg: &Config,
    ncfg: &NativeConfig,
    bundle: &Bundle,
    secrets: &Secrets,
    persist: bool,
) -> Result<()> {
    let layout = Layout::new(&cfg.data_dir);
    layout.create()?;
    let template = fs::read_to_string(bundle.config_template())
        .with_context(|| format!("reading {}", bundle.config_template().display()))?;
    let config = runtime_config(&template, &cfg.mounts, &protected_paths(cfg, &layout))?;
    crate::fsutil::write_private_atomic(&layout.config(), config.as_bytes())?;
    let listener = canvases::listener(&[cfg.port, ncfg.api_port, ncfg.viz_port])?;
    let caddyfile = caddyfile(
        cfg.port,
        cfg.bind,
        ncfg.api_port,
        ncfg.viz_port,
        listener.local_addr()?.port(),
        &bundle.web(),
    )?;
    crate::fsutil::write_private_atomic(&layout.caddyfile(), caddyfile.as_bytes())?;
    let mut cfg = cfg.clone();
    let codex_busy = health::port_in_use(Ipv4Addr::LOCALHOST, crate::commands::CODEX_CALLBACK_PORT)
        == health::PortProbe::Busy;
    cfg.codex_oauth =
        cfg.codex_oauth && crate::commands::codex_survives_port_check(true, codex_busy);
    let plan = plan(&cfg, ncfg, bundle, &layout, secrets)?;
    if persist {
        persist_mode(&cfg.data_dir, Mode::Native)?;
    }
    crate::logs::rotate_prev_log(&plan.log);
    for m in &cfg.mounts {
        eprintln!(
            "note: agents run as you and are pointed at {}",
            m.host.display()
        );
    }
    let pid_file = pid_file(&cfg);
    let supervisor = spawn_supervisor(&plan, &pid_file, cfg.port, listener)?;
    if let Some(w) = crate::commands::bind_exposure_warning(cfg.bind, cfg.port) {
        eprintln!("{w}");
    }
    println!("starting natively — waiting for {}…", cfg.app_url());
    let deadline = Instant::now() + HEALTH_TIMEOUT;
    loop {
        if health::is_healthy(cfg.bind, cfg.port, "/health") {
            println!("up (native) → {}", cfg.app_url());
            return Ok(());
        }
        if child_exited(supervisor) {
            crate::proc::clear(&pid_file);
            bail!(
                "native stack exited during startup — see {}",
                plan.log.display()
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for the native stack — see {}",
                plan.log.display()
            );
        }
        std::thread::sleep(HEALTH_INTERVAL);
    }
}

/// Reaps `pid` if it exited; a zombie child still answers `kill(pid, 0)`.
fn child_exited(pid: i32) -> bool {
    let mut status = 0;
    // SAFETY: non-blocking wait on our own child; status is a local.
    let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    rc == pid || (rc == -1 && !crate::proc::is_alive(pid))
}

/// Fork the detached supervisor and record it; returns its pid.
fn spawn_supervisor(
    plan: &Plan,
    pid_file: &Path,
    port: u16,
    listener: std::net::TcpListener,
) -> Result<i32> {
    if let Some(parent) = plan.log.parent() {
        fs::create_dir_all(parent)?;
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&plan.log)
        .with_context(|| format!("opening {}", plan.log.display()))?;
    // SAFETY: `up` is single-threaded here (no runtime or UI);
    // the child only execs children via std and exits without returning.
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()).context("forking the native supervisor"),
        0 => {
            let code = run_supervisor_child(plan, &log, pid_file, listener);
            std::process::exit(code)
        }
        pid => {
            crate::proc::write_app(pid_file, pid, port)?;
            Ok(pid)
        }
    }
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn request_stop(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn run_supervisor_child(
    plan: &Plan,
    log: &fs::File,
    pid_file: &Path,
    listener: std::net::TcpListener,
) -> i32 {
    use std::os::fd::AsRawFd;
    // SAFETY: plain syscalls on fds we own, in the freshly forked child; the
    // handler only stores an atomic.
    unsafe {
        libc::setsid();
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
        }
        libc::dup2(log.as_raw_fd(), 1);
        libc::dup2(log.as_raw_fd(), 2);
        // The supervisor holds the runtime's secrets in memory.
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let handler = request_stop as extern "C" fn(libc::c_int);
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
    }
    let code = match canvases::run(plan, listener) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("[native] supervisor failed: {e:#}");
            1
        }
    };
    let me = std::process::id() as i32;
    // Agent process groups outlive their parent; this session is ours alone.
    crate::proc::kill_session_members(me, me);
    for launch in &plan.children {
        if let Some((path, _)) = &launch.secrets {
            let _ = fs::remove_file(path);
        }
    }
    if crate::proc::running_pid(pid_file) == Some(me) {
        crate::proc::clear(pid_file);
    }
    code
}

/// Inherited `SATURN_*`/`VIZ_*` never reach a child; only the plan's do.
fn command(
    plan: &Plan,
    launch: &Launch,
    inherited: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Result<Command> {
    let mut cmd = Command::new(&launch.program);
    cmd.args(&launch.args).current_dir(&plan.cwd).env_clear();
    for (key, value) in inherited {
        let k = key.to_string_lossy();
        if !(k.starts_with("SATURN_") || k.starts_with("VIZ_")) {
            cmd.env(key, value);
        }
    }
    cmd.envs(launch.env.iter().map(|(k, v)| (k, v)));
    let log = fs::OpenOptions::new().append(true).open(&plan.log)?;
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    Ok(cmd)
}

/// Finder and Spotlight start apps with only the system directories on PATH,
/// where agents would miss Homebrew's and the user's tools. Others are kept.
fn extend_finder_path(env: &mut [(std::ffi::OsString, std::ffi::OsString)]) {
    const FINDER: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
    let home = env.iter().find(|(key, _)| key == "HOME");
    let home = home.map(|(_, home)| home.clone()).unwrap_or_default();
    let Some((_, path)) = env.iter_mut().find(|(k, v)| k == "PATH" && v == FINDER) else {
        return;
    };
    // Homebrew first: /usr/bin's git and python3 may only offer to install.
    *path = format!("/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:{FINDER}").into();
    if Path::new(&home).is_absolute() {
        for dir in [".local/bin", ".cargo/bin"] {
            path.push(":");
            path.push(Path::new(&home).join(dir));
        }
    }
}

fn prepare(plan: &Plan, launch: &Launch) -> Result<Command> {
    if let Some((path, body)) = &launch.secrets {
        crate::fsutil::write_private_atomic(path, body.as_bytes())?;
    }
    let mut inherited: Vec<_> = std::env::vars_os().collect();
    if cfg!(target_os = "macos") {
        extend_finder_path(&mut inherited);
    }
    command(plan, launch, &inherited)
}

fn spawn(plan: &Plan, launch: &Launch) -> Result<Child> {
    prepare(plan, launch)?
        .spawn()
        .with_context(|| format!("starting {}", launch.program.display()))
}

/// Run every child until one exits or a stop is requested; restart only
/// `saturn` on exit code 75.
#[cfg(test)]
pub fn supervise(plan: &Plan) -> Result<i32> {
    supervise_with(plan, || Ok(()))
}

fn supervise_with(plan: &Plan, tick: impl FnMut() -> Result<()>) -> Result<i32> {
    let mut kids: Vec<(usize, Child)> = Vec::new();
    let result = run_children(plan, &mut kids, tick);
    stop_children(&mut kids);
    result
}

fn run_children(
    plan: &Plan,
    kids: &mut Vec<(usize, Child)>,
    mut tick: impl FnMut() -> Result<()>,
) -> Result<i32> {
    for (i, launch) in plan.children.iter().enumerate() {
        kids.push((i, spawn(plan, launch)?));
    }
    let restartable = plan.children.len() - 1;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        if STOP.load(std::sync::atomic::Ordering::SeqCst) {
            eprintln!("[native] stop requested; stopping the stack");
            return Ok(0);
        }
        tick()?;
        for (i, child) in kids.iter_mut() {
            let i = *i;
            let Some(status) = child.try_wait()? else {
                continue;
            };
            let name = plan.children[i].name;
            if i == restartable && status.code() == Some(IMPORT_RESTART_CODE) {
                eprintln!("[native] canvas-import restart — relaunching {name} only");
                *child = spawn(plan, &plan.children[i])?;
                continue;
            }
            eprintln!("[native] {name} exited ({status}); stopping the stack");
            return Ok(status.code().unwrap_or(1));
        }
    }
}

fn stop_children(kids: &mut [(usize, Child)]) {
    for (_, child) in kids.iter_mut() {
        if child.try_wait().ok().flatten().is_none() {
            // SAFETY: signalling our own unreaped child; no memory effects.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && kids
            .iter_mut()
            .any(|(_, c)| c.try_wait().ok().flatten().is_none())
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (_, child) in kids.iter_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Stop the native stack, supervised or orphaned; returns whether any of it
/// was alive.
pub fn stop(cfg: &Config) -> Result<bool> {
    let pid_file = pid_file(cfg);
    let _ = fs::remove_file(secrets_file(cfg));
    let mut alive = false;
    if let Some((sid, start)) = crate::proc::read_entry(&pid_file) {
        if !crate::proc::session_members(sid, start).is_empty() {
            crate::proc::terminate_session(sid, start)?;
            alive = true;
        }
    }
    crate::proc::clear(&pid_file);
    Ok(!session::orphans(cfg, true)?.is_empty() || alive)
}

pub fn status(cfg: &Config) -> Result<()> {
    let layout = Layout::new(&cfg.data_dir);
    println!("mode     : native");
    println!(
        "status   : {}",
        crate::commands::running_label(is_running(cfg))
    );
    println!("url      : {}", cfg.app_url());
    let healthy = health::is_healthy(cfg.bind, cfg.port, "/health");
    println!("health   : {}", crate::commands::health_label(healthy));
    println!("data dir : {}", layout.root.display());
    println!("log      : {}", layout.log_file().display());
    let bundle = match NativeConfig::from_env().map(|n| bundle_source(&n)) {
        Ok(bundles::Source::Env(dir)) => format!("{} ({BUNDLE_ENV})", dir.display()),
        Ok(bundles::Source::Release(v)) => {
            let dir = layout.bundles().join(&v);
            let state = if Bundle::open(&dir).is_ok() {
                "installed"
            } else {
                "fetched on next up"
            };
            format!("{} ({state})", dir.display())
        }
        Ok(bundles::Source::Dev) => format!("unset ({BUNDLE_ENV})"),
        Err(e) => format!("invalid config: {e:#}"),
    };
    println!("bundle   : {bundle}");
    println!(
        "secrets  : {} ({})",
        cfg.secrets_file.display(),
        if cfg.secrets_file.exists() {
            "present"
        } else {
            "none"
        }
    );
    println!("{}", crate::commands::launcher_line());
    Ok(())
}

/// Self-update the launcher, then install the bundle the resulting launcher
/// version runs; the bundle error is what the command returns.
pub fn update(cfg: &Config) -> Result<()> {
    // Held across the install so a starting `up` cannot race the bundle dir.
    let lock = up_lock(
        &cfg.run_dir,
        || has_live_stack(cfg),
        Duration::from_secs(15),
    )?;
    let live = has_live_stack(cfg);
    let exclusive = update_exclusive(lock.is_some(), live)?;
    let current = env!("SATURN_VERSION");
    let result = crate::selfupdate::self_update(current);
    let line = crate::commands::selfupdate_summary(&result);
    if result.is_err() {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
    let ncfg = NativeConfig::from_env()?;
    let target = update_target(&result, current);
    let source = update_source(
        target.as_deref(),
        ncfg.bundle.as_deref(),
        crate::selfupdate::is_release_install(),
        current,
    );
    let version = match source {
        bundles::Source::Env(dir) => {
            println!(
                "native mode runs {BUNDLE_ENV}={}; no bundle to fetch",
                dir.display()
            );
            return Ok(());
        }
        bundles::Source::Dev => {
            println!("development launcher: native bundles come from {BUNDLE_ENV}");
            return Ok(());
        }
        bundles::Source::Release(version) => version,
    };
    let fetch = bundles::release_fetch(&version);
    let bundle = bundles::ensure(
        &Layout::new(&cfg.data_dir).bundles(),
        &version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &fetch,
        exclusive,
    )?;
    println!("native bundle {version} ready → {}", bundle.root.display());
    if live && target.is_some() {
        println!("restart to run it: saturn down && saturn up");
    }
    drop(lock);
    Ok(())
}

/// Whether `update` owns the bundle dir: the `up` lock is ours and no stack,
/// supervised or orphaned, runs from it. A held lock with nothing live is
/// an `up` mid-start.
fn update_exclusive(locked: bool, live_stack: bool) -> Result<bool> {
    if !locked && !live_stack {
        bail!("another `saturn up` is starting Saturn — retry `saturn update` once it is up");
    }
    Ok(locked && !live_stack)
}

/// The bundle `update` installs: the self-updated launcher's version (always
/// a release), else this launcher's own.
fn update_source(
    updated_to: Option<&str>,
    env_bundle: Option<&Path>,
    is_release: bool,
    current: &str,
) -> bundles::Source {
    match updated_to {
        Some(to) => bundles::source(env_bundle, true, to),
        None => bundles::source(env_bundle, is_release, current),
    }
}

/// The launcher version a successful self-update installed, if any.
fn update_target(result: &Result<crate::selfupdate::Outcome>, current: &str) -> Option<String> {
    match result {
        Ok(crate::selfupdate::Outcome::Updated { to, .. }) if to != current => Some(to.clone()),
        _ => None,
    }
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
