//! Runtime configuration for the self-host launcher.
//!
//! Env-knob driven (`SATURN_*`). The default image is the published ghcr ref —
//! the launcher pulls a prebuilt image; it never builds from source.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::runtime::Mount;

/// Default published image; pulled prebuilt, never built locally.
pub const DEFAULT_IMAGE: &str = "ghcr.io/zer0dot/saturn:latest";
/// The default image's former name; nothing moves its `:latest` any more.
const RETIRED_IMAGE: &str = "ghcr.io/zer0dot/saturn-tenant";
const DEFAULT_PORT: u16 = 8080;
const DEFAULT_CPUS: u32 = 4;
const DEFAULT_MEM_MIB: u32 = 4096;
const DEFAULT_BIND: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// Fully-resolved launcher configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Host port forwarded to the guest's `:8080` (Caddy).
    pub port: u16,
    /// Host address the app port binds on (from `--bind` / `SATURN_BIND`).
    /// Non-loopback serves Saturn to that network over plain HTTP.
    pub bind: Ipv4Addr,
    /// Host directory holding the `/data` block image — persists across boots.
    pub data_dir: PathBuf,
    /// Persisted boot secrets, kept OUTSIDE `data_dir` so they never live on the
    /// guest-visible volume.
    pub secrets_file: PathBuf,
    /// Ephemeral run state (guest log); lives under the XDG runtime dir.
    pub run_dir: PathBuf,
    /// The invoking user; inside the boot's user namespace getuid answers 0.
    pub uid: u32,
    /// Where the pulled image is unpacked to a bootable rootfs. Under the XDG
    /// cache dir — regenerable from a re-pull, so not precious like `data_dir`.
    pub image_dir: PathBuf,
    /// OCI image reference to pull and boot.
    pub image: String,
    pub cpus: u32,
    pub mem_mib: u32,
    /// Opt-in host→guest virtio-fs shares (from `--mount` / `SATURN_MOUNTS`).
    /// Empty by default — never mount host files unless asked.
    pub mounts: Vec<Mount>,
    /// Host `RUST_LOG`, forwarded into the guest so runtime verbosity is
    /// tunable without an image rebuild.
    pub rust_log: Option<String>,
    /// Existing trusted runtime public URL, carried to the core VM only.
    /// Canonicalized scheme/authority; absent preserves local HTTP bootstrap.
    pub external_base_url: Option<String>,
    /// Max agents on the canvas (from `--cap` / `SATURN_CAP`). `Some(0)` =
    /// uncapped; `None` = the image's baked default.
    pub cap: Option<u32>,
    /// Max tool-call rounds per agent turn (from `--tool-rounds` /
    /// `SATURN_TOOL_ROUNDS`). `None` = the image's baked default.
    pub tool_rounds: Option<u32>,
    /// Dispatcher concurrency cap — max agents executing at once (from
    /// `--max-concurrent` / `SATURN_MAX_CONCURRENT`). `None` = image default.
    pub max_concurrent: Option<u32>,
    /// Requested `/data` image size in GiB (from `--size` /
    /// SATURN_DATA_SIZE_GIB). Grow-only; `None` = keep the current size
    /// (8 GiB default on first boot).
    pub data_size_gib: Option<u64>,
    /// Expose ChatGPT (Codex) sign-in: forwards the callback port OpenAI's
    /// client registration pins and turns the runtime routes on. Cleared at
    /// boot when that port is already taken, since the forward would fail.
    pub codex_oauth: bool,
}

/// CLI flag overrides; `None`/empty/false leaves the env or default in place.
#[derive(Debug, Default)]
pub struct Overrides {
    pub port: Option<u16>,
    pub bind: Option<Ipv4Addr>,
    pub image: Option<String>,
    pub cpus: Option<u32>,
    pub mem_mib: Option<u32>,
    pub data_dir: Option<PathBuf>,
    pub mounts: Vec<String>,
    pub cap: Option<u32>,
    pub tool_rounds: Option<u32>,
    pub max_concurrent: Option<u32>,
    pub data_size_gib: Option<u64>,
    pub no_codex_oauth: bool,
}

impl Config {
    /// Resolve from the real process environment and user directories.
    pub fn from_env() -> Result<Config> {
        let dirs = directories::ProjectDirs::from("", "", "saturn-selfhost")
            .context("cannot determine user config/runtime directories")?;
        let home = directories::BaseDirs::new()
            .context("cannot determine home directory")?
            .home_dir()
            .to_path_buf();
        Config::resolve(
            &home,
            dirs.config_dir(),
            dirs.cache_dir(),
            dirs.runtime_dir(),
            |k| std::env::var(k).ok(),
        )
    }

    /// Pure resolution from explicit inputs — the seam tests drive so they never
    /// mutate global process env (which would race across the test binary).
    ///
    /// `runtime_dir` is `None` on platforms without an XDG runtime dir; we fall
    /// back to a `saturn-selfhost` subdir of the system temp dir.
    pub fn resolve(
        home: &Path,
        config_dir: &Path,
        cache_dir: &Path,
        runtime_dir: Option<&Path>,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Config> {
        let data_dir = match get("SATURN_HOME") {
            Some(v) => PathBuf::from(v),
            None => home.join(".saturn"),
        };
        let run_dir = runtime_dir
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("saturn-selfhost"));

        let mounts = match get("SATURN_MOUNTS") {
            Some(raw) => crate::mounts::parse_env_list(&raw)?,
            None => Vec::new(),
        };

        let cfg = Config {
            port: parse_or("SATURN_PORT", DEFAULT_PORT, &get)?,
            bind: parse_or("SATURN_BIND", DEFAULT_BIND, &get)?,
            data_dir,
            secrets_file: config_dir.join("secrets.env"),
            run_dir,
            // SAFETY: getuid has no failure mode and no memory effects.
            uid: unsafe { libc::getuid() },
            image_dir: cache_dir.join("rootfs"),
            image: current_image(get("SATURN_IMAGE").unwrap_or_else(|| DEFAULT_IMAGE.to_string())),
            cpus: parse_or("SATURN_CPUS", DEFAULT_CPUS, &get)?,
            mem_mib: parse_or("SATURN_MEM_MIB", DEFAULT_MEM_MIB, &get)?,
            mounts,
            rust_log: get("RUST_LOG"),
            external_base_url: get("SATURN_API__EXTERNAL_BASE_URL")
                .map(|raw| canonical_external_base_url(&raw))
                .transpose()?,
            cap: parse_opt("SATURN_CAP", &get)?,
            tool_rounds: parse_opt("SATURN_TOOL_ROUNDS", &get)?,
            max_concurrent: parse_opt("SATURN_MAX_CONCURRENT", &get)?,
            data_size_gib: parse_opt("SATURN_DATA_SIZE_GIB", &get)?,
            // On unless explicitly disabled; the boot-time port probe is the
            // other gate.
            codex_oauth: !matches!(get("SATURN_CODEX_OAUTH").as_deref(), Some("0" | "false")),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Positional form of [`Self::apply`] for the CLI entry point.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_overrides(
        &mut self,
        port: Option<u16>,
        image: Option<String>,
        cpus: Option<u32>,
        mem_mib: Option<u32>,
        data_dir: Option<PathBuf>,
        mounts: Vec<String>,
        cap: Option<u32>,
        tool_rounds: Option<u32>,
        max_concurrent: Option<u32>,
        data_size_gib: Option<u64>,
        no_codex_oauth: bool,
        bind: Option<Ipv4Addr>,
    ) -> Result<()> {
        self.apply(Overrides {
            port,
            bind,
            image,
            cpus,
            mem_mib,
            data_dir,
            mounts,
            cap,
            tool_rounds,
            max_concurrent,
            data_size_gib,
            no_codex_oauth,
        })
    }

    /// Apply CLI flag overrides (each wins over the env/default it replaces),
    /// then re-validate — a `--port 0` is as invalid as `SATURN_PORT=0`.
    pub fn apply(&mut self, o: Overrides) -> Result<()> {
        // Flag-only opt-out: absent means "leave the env/default alone".
        if o.no_codex_oauth {
            self.codex_oauth = false;
        }
        self.port = o.port.unwrap_or(self.port);
        self.bind = o.bind.unwrap_or(self.bind);
        self.cpus = o.cpus.unwrap_or(self.cpus);
        self.mem_mib = o.mem_mib.unwrap_or(self.mem_mib);
        self.cap = o.cap.or(self.cap);
        self.tool_rounds = o.tool_rounds.or(self.tool_rounds);
        self.max_concurrent = o.max_concurrent.or(self.max_concurrent);
        self.data_size_gib = o.data_size_gib.or(self.data_size_gib);
        if let Some(i) = o.image {
            self.image = current_image(i);
        }
        if let Some(d) = o.data_dir {
            self.data_dir = d;
        }
        // Flag wins over env: any `--mount` replaces the SATURN_MOUNTS list whole.
        if !o.mounts.is_empty() {
            self.mounts = o
                .mounts
                .iter()
                .map(|s| crate::mounts::parse_spec(s))
                .collect::<Result<Vec<_>>>()?;
            crate::mounts::check_no_duplicate_guests(&self.mounts)?;
        }
        self.validate()
    }

    /// Reject values that parse but can't boot a VM: a 0 port (OS-ephemeral —
    /// meaningless for a fixed forward) or 0 cpus/mem (libkrun fails opaquely
    /// downstream). Caught here so the error names the knob, not 20 frames deep.
    fn validate(&self) -> Result<()> {
        if let Some(raw) = &self.external_base_url {
            canonical_external_base_url(raw)?;
        }
        if self.port == 0 {
            anyhow::bail!("port must be 1-65535, got 0 (SATURN_PORT / --port)");
        }
        if self.cpus == 0 {
            anyhow::bail!("cpus must be >= 1, got 0 (SATURN_CPUS / --cpus)");
        }
        if self.mem_mib == 0 {
            anyhow::bail!("mem must be >= 1 MiB, got 0 (SATURN_MEM_MIB / --mem)");
        }
        if self.tool_rounds == Some(0) {
            anyhow::bail!("tool rounds must be >= 1, got 0 (SATURN_TOOL_ROUNDS / --tool-rounds)");
        }
        if self.max_concurrent == Some(0) {
            anyhow::bail!(
                "max concurrent must be >= 1, got 0 (SATURN_MAX_CONCURRENT / --max-concurrent)"
            );
        }
        if self.data_size_gib == Some(0) {
            anyhow::bail!("data size must be >= 1 GiB, got 0 (SATURN_DATA_SIZE_GIB / --size)");
        }
        Ok(())
    }

    /// The browser-facing URL. Always `localhost` — the loopback forward is
    /// bound unconditionally, so it works regardless of `--bind`.
    pub fn app_url(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    /// Where pull/update record the unpacked image's version. A sibling of the
    /// rootfs, never inside it — a file at the rootfs root would leak into guest /.
    pub fn image_version_file(&self) -> PathBuf {
        self.image_dir.with_file_name("image-version")
    }

    /// Guest console log path.
    pub fn log_file(&self) -> PathBuf {
        self.run_dir.join("vm.log")
    }

    /// VM pidfile path — records the booted guest's PID for lifecycle commands.
    pub fn pid_file(&self) -> PathBuf {
        self.run_dir.join("vm.pid")
    }

    /// passt pidfile path — records the host-side userspace-network backend's PID
    /// so `down`/`nuke` can stop it alongside the VM. passt outlives the `up`
    /// process (orphaned to init), so it is not a child we can reap.
    pub fn passt_pid_file(&self) -> PathBuf {
        self.run_dir.join("passt.pid")
    }

    /// passt log path — must differ from [`Self::log_file`], which libkrun
    /// truncates at VM start (a shared file loses the backend's startup lines).
    pub fn passt_log_file(&self) -> PathBuf {
        self.run_dir.join("passt.log")
    }

    pub fn passt_sock(&self) -> PathBuf {
        self.capped_sock("passt.sock")
    }

    /// A unix socket path has a hard `sun_path` cap; a deep `XDG_RUNTIME_DIR`
    /// would overflow it, so fall back to a short per-user directory.
    fn capped_sock(&self, name: &str) -> PathBuf {
        let preferred = self.run_dir.join(name);
        if preferred.as_os_str().len() <= SOCK_PATH_MAX {
            return preferred;
        }
        short_sock(&std::env::temp_dir(), self.uid, name)
    }

    /// gvproxy pidfile path — same lifecycle role as [`Self::passt_pid_file`],
    /// for the macOS network backend.
    pub fn gvproxy_pid_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.pid")
    }

    /// gvproxy's unixgram vfkit socket — the net device endpoint libkrun sends
    /// guest frames to.
    pub fn gvproxy_vfkit_sock(&self) -> PathBuf {
        self.capped_sock("gvproxy-net.sock")
    }

    /// gvproxy's control API socket — carries the port-forward expose requests.
    pub fn gvproxy_api_sock(&self) -> PathBuf {
        self.capped_sock("gvproxy-api.sock")
    }

    /// Generated gvproxy stack config (suppresses its guest->host conveniences).
    pub fn gvproxy_config_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.yaml")
    }

    /// Control API token gvproxy reads at startup; only the launcher holds it.
    pub fn gvproxy_token_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.token")
    }

    /// gvproxy log path — kept off the truncated console log like
    /// [`Self::passt_log_file`].
    pub fn gvproxy_log_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.log")
    }

    /// The `0700` boot-share dir under the tmpfs run dir. Holds the `0600` guest
    /// env file and boot helpers, delivered over a dedicated virtio-fs share so
    /// the secrets never ride the guest kernel cmdline. Rewritten each `up`.
    pub fn boot_dir(&self) -> PathBuf {
        self.run_dir.join("boot")
    }

    /// The `/data` filesystem image — a guest-owned ext4 block device, so the
    /// guest's `agent` user can own files without a host subuid range. Lives in
    /// `data_dir` (which persists across boots).
    pub fn data_image(&self) -> PathBuf {
        self.data_dir.join("data.img")
    }

    /// The `0600` boot-env ext4 image (macOS only), rebuilt from
    /// [`Self::boot_dir`] each `up` and removed after health. The macOS run dir
    /// is disk-backed, so the plaintext image touches host disk in between.
    pub fn boot_env_image(&self) -> PathBuf {
        self.run_dir.join("bootenv.img")
    }
}

/// Max usable unix-socket path length (`sun_path` incl. NUL: 108 on Linux,
/// 104 on macOS).
#[cfg(not(target_os = "macos"))]
const SOCK_PATH_MAX: usize = 107;
#[cfg(target_os = "macos")]
const SOCK_PATH_MAX: usize = 103;

fn short_sock(temp: &Path, uid: u32, name: &str) -> PathBuf {
    let dir = format!("saturn-selfhost-{uid}");
    let preferred = temp.join(&dir).join(name);
    if preferred.as_os_str().len() <= SOCK_PATH_MAX {
        return preferred;
    }
    Path::new("/tmp").join(dir).join(name)
}

/// Trusted runtime configuration is normalized separately from strict browser
/// Origin headers. Match existing public-URL trimming and root-slash semantics;
/// reject credential-bearing URLs without echoing them in an error or log.
fn canonical_external_base_url(raw: &str) -> Result<String> {
    const ERROR: &str = "SATURN_API__EXTERNAL_BASE_URL must be an HTTP(S) scheme/host URL without credentials, embedded path, query, or fragment";
    anyhow::ensure!(!raw.bytes().any(|byte| byte.is_ascii_control()), ERROR);
    let raw = raw.trim().trim_end_matches('/');
    let (_, authority) = raw
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!(ERROR))?;
    anyhow::ensure!(!authority.contains(['/', '\\']), ERROR);
    let url = reqwest::Url::parse(raw).map_err(|_| anyhow::anyhow!(ERROR))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        ERROR
    );
    let origin = url.origin().ascii_serialization();
    let authority = origin.split_once("://").map(|(_, host)| host).unwrap_or("");
    anyhow::ensure!(
        !authority.is_empty()
            && authority.bytes().all(|byte| byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')),
        ERROR
    );
    Ok(origin)
}

/// The retired default follows the rename; every other reference, including a
/// pin to an old release, is the operator's choice.
fn current_image(image: String) -> String {
    match image.strip_prefix(RETIRED_IMAGE) {
        Some("" | ":latest") => DEFAULT_IMAGE.to_string(),
        _ => image,
    }
}

/// Parse a numeric env override, or fall back to `default`. An *present but
/// unparseable* value is a hard error — silently defaulting a typo'd port would
/// boot on the wrong port and look like a hang.
fn parse_or<T>(key: &str, default: T, get: &impl Fn(&str) -> Option<String>) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    Ok(parse_opt(key, get)?.unwrap_or(default))
}

fn parse_opt<T>(key: &str, get: &impl Fn(&str) -> Option<String>) -> Result<Option<T>>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    get(key)
        .map(|raw| {
            raw.parse()
                .map_err(|e| anyhow::anyhow!("{key}={raw:?} is not a valid value: {e}"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsutil::scratch;
    use std::collections::HashMap;

    fn cfg(env: &[(&str, &str)]) -> Result<Config> {
        let map: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::resolve(
            Path::new("/home/u"),
            Path::new("/home/u/.config/saturn-selfhost"),
            Path::new("/home/u/.cache/saturn-selfhost"),
            Some(Path::new("/run/user/1000/saturn-selfhost")),
            |k| map.get(k).cloned(),
        )
    }

    #[test]
    fn existing_public_url_is_optional_and_normalized_for_the_core() {
        assert_eq!(cfg(&[]).unwrap().external_base_url, None);
        for (raw, expected) in [
            ("https://saturn.example.com", "https://saturn.example.com"),
            (
                "  HTTPS://SATURN.example.com:443/  ",
                "https://saturn.example.com",
            ),
            ("http://localhost:9000/", "http://localhost:9000"),
            ("https://[::1]:9443", "https://[::1]:9443"),
        ] {
            let configured = cfg(&[("SATURN_API__EXTERNAL_BASE_URL", raw)]).unwrap();
            assert_eq!(configured.external_base_url.as_deref(), Some(expected));
            assert_eq!(configured.app_url(), "http://localhost:8080");
        }
    }

    #[test]
    fn invalid_public_url_fails_without_echoing_credentials() {
        for raw in [
            "",
            "saturn.test",
            "ftp://saturn.test",
            "https://user:secret@saturn.test",
            "https://saturn.test/path",
            "https://saturn.test/path/..",
            "https://saturn.test/.",
            "https://saturn.test\\path",
            "https://saturn.test?q=secret",
            "https://saturn.test#secret",
            "https://sat\nurn.test",
            "https://saturn_bad.test",
        ] {
            let error = cfg(&[("SATURN_API__EXTERNAL_BASE_URL", raw)])
                .unwrap_err()
                .to_string();
            assert!(error.contains("SATURN_API__EXTERNAL_BASE_URL"));
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn defaults_when_env_empty() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.port, 8080);
        assert_eq!(c.bind, Ipv4Addr::LOCALHOST);
        assert_eq!(c.cpus, 4);
        assert_eq!(c.mem_mib, 4096);
        assert_eq!(c.image, DEFAULT_IMAGE);
        assert_eq!(c.data_dir, PathBuf::from("/home/u/.saturn"));
        assert_eq!(
            c.secrets_file,
            PathBuf::from("/home/u/.config/saturn-selfhost/secrets.env")
        );
        assert_eq!(
            c.image_dir,
            PathBuf::from("/home/u/.cache/saturn-selfhost/rootfs")
        );
    }

    #[test]
    fn run_state_lives_in_the_short_run_dir() {
        let c = cfg(&[]).unwrap();
        let run = Path::new("/run/user/1000/saturn-selfhost");
        for (path, name) in [
            (c.log_file(), "vm.log"),
            (c.passt_pid_file(), "passt.pid"),
            (c.passt_sock(), "passt.sock"),
            // Backend logs stay off vm.log, which libkrun truncates at VM start.
            (c.passt_log_file(), "passt.log"),
            (c.gvproxy_log_file(), "gvproxy.log"),
            (c.gvproxy_pid_file(), "gvproxy.pid"),
            (c.gvproxy_vfkit_sock(), "gvproxy-net.sock"),
            (c.gvproxy_api_sock(), "gvproxy-api.sock"),
            (c.gvproxy_config_file(), "gvproxy.yaml"),
            (c.gvproxy_token_file(), "gvproxy.token"),
        ] {
            assert_eq!(path, run.join(name));
        }
    }

    #[test]
    fn image_version_file_is_a_rootfs_sibling_not_inside_it() {
        let c = cfg(&[]).unwrap();
        assert_eq!(
            c.image_version_file(),
            PathBuf::from("/home/u/.cache/saturn-selfhost/image-version")
        );
        assert!(!c.image_version_file().starts_with(&c.image_dir));
    }

    #[test]
    fn env_overrides_apply() {
        let c = cfg(&[
            ("SATURN_PORT", "9000"),
            ("SATURN_HOME", "/mnt/saturn"),
            ("SATURN_IMAGE", "ghcr.io/zer0dot/saturn:abc123"),
            ("SATURN_CPUS", "8"),
            ("SATURN_MEM_MIB", "8192"),
        ])
        .unwrap();
        assert_eq!(c.port, 9000);
        assert_eq!(c.data_dir, PathBuf::from("/mnt/saturn"));
        assert_eq!(c.image, "ghcr.io/zer0dot/saturn:abc123");
        assert_eq!(c.cpus, 8);
        assert_eq!(c.mem_mib, 8192);
    }

    #[test]
    fn only_the_retired_default_image_follows_the_rename() {
        const NEW: &str = "ghcr.io/zer0dot/saturn:latest";
        assert_eq!(cfg(&[]).unwrap().image, NEW, "fresh install");
        for (configured, booted) in [
            ("ghcr.io/zer0dot/saturn-tenant:latest", NEW),
            ("ghcr.io/zer0dot/saturn-tenant", NEW),
            (
                "ghcr.io/zer0dot/saturn-tenant:selfhost-v0.3.7",
                "ghcr.io/zer0dot/saturn-tenant:selfhost-v0.3.7",
            ),
            (
                "ghcr.io/zer0dot/saturn-tenant@sha256:abc123",
                "ghcr.io/zer0dot/saturn-tenant@sha256:abc123",
            ),
            (
                "registry.example/me/saturn-tenant:latest",
                "registry.example/me/saturn-tenant:latest",
            ),
            ("localhost:5000/custom", "localhost:5000/custom"),
        ] {
            let from_env = cfg(&[("SATURN_IMAGE", configured)]).unwrap();
            assert_eq!(from_env.image, booted, "SATURN_IMAGE={configured}");
            let mut c = cfg(&[]).unwrap();
            c.apply(Overrides {
                image: Some(configured.into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(c.image, booted, "--image {configured}");
        }
    }

    #[test]
    fn rust_log_resolves_from_host_env() {
        assert_eq!(cfg(&[]).unwrap().rust_log, None);
        assert_eq!(
            cfg(&[("RUST_LOG", "saturn=trace")])
                .unwrap()
                .rust_log
                .as_deref(),
            Some("saturn=trace")
        );
    }

    #[test]
    fn optional_knobs_parse_from_env_and_flag_wins() {
        type Knob = fn(&Config) -> Option<u64>;
        let cases: [(&str, Overrides, Knob); 4] = [
            (
                "SATURN_CAP",
                Overrides {
                    cap: Some(20),
                    ..Default::default()
                },
                |c| c.cap.map(u64::from),
            ),
            (
                "SATURN_TOOL_ROUNDS",
                Overrides {
                    tool_rounds: Some(20),
                    ..Default::default()
                },
                |c| c.tool_rounds.map(u64::from),
            ),
            (
                "SATURN_MAX_CONCURRENT",
                Overrides {
                    max_concurrent: Some(20),
                    ..Default::default()
                },
                |c| c.max_concurrent.map(u64::from),
            ),
            (
                "SATURN_DATA_SIZE_GIB",
                Overrides {
                    data_size_gib: Some(20),
                    ..Default::default()
                },
                |c| c.data_size_gib,
            ),
        ];
        for (key, flag, knob) in cases {
            assert_eq!(knob(&cfg(&[]).unwrap()), None, "{key}");
            assert!(cfg(&[(key, "lots")]).is_err(), "{key}");
            let mut c = cfg(&[(key, "30")]).unwrap();
            assert_eq!(knob(&c), Some(30), "{key}");
            c.apply(flag).unwrap();
            // Only this knob moves: every sibling keeps its env/default value.
            assert_eq!(c, cfg(&[(key, "20")]).unwrap(), "{key}");
        }
    }

    #[test]
    fn bind_parses_from_env_and_flag_wins() {
        assert_eq!(cfg(&[]).unwrap().bind, Ipv4Addr::LOCALHOST);
        assert_eq!(
            cfg(&[("SATURN_BIND", "0.0.0.0")]).unwrap().bind,
            Ipv4Addr::UNSPECIFIED
        );
        assert!(cfg(&[("SATURN_BIND", "not-an-ip")]).is_err());

        let mut c = cfg(&[("SATURN_BIND", "0.0.0.0")]).unwrap();
        c.apply(Overrides {
            bind: Some(Ipv4Addr::new(100, 64, 0, 5)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.bind, Ipv4Addr::new(100, 64, 0, 5));
    }

    #[test]
    fn app_url_stays_localhost_for_every_bind() {
        let mut c = cfg(&[]).unwrap();
        c.port = 9000;
        for bind in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(100, 64, 0, 5),
        ] {
            c.bind = bind;
            assert_eq!(c.app_url(), "http://localhost:9000");
        }
    }

    /// The flag frees host :1455 for the `codex` CLI; absent must not force it
    /// back on over an env opt-out.
    #[test]
    fn no_codex_oauth_flag_overrides_the_default_and_absence_preserves_env() {
        let mut c = cfg(&[]).unwrap();
        c.apply(Overrides {
            no_codex_oauth: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!c.codex_oauth);

        let mut off = cfg(&[("SATURN_CODEX_OAUTH", "0")]).unwrap();
        off.apply(Overrides::default()).unwrap();
        assert!(!off.codex_oauth, "no flag must not re-enable it");
    }

    /// On by default; only the two explicit falsey spellings disable it, so a
    /// typo can't silently drop the sign-in.
    #[test]
    fn codex_oauth_is_opt_out_via_two_spellings() {
        assert!(cfg(&[]).unwrap().codex_oauth);
        assert!(!cfg(&[("SATURN_CODEX_OAUTH", "0")]).unwrap().codex_oauth);
        assert!(!cfg(&[("SATURN_CODEX_OAUTH", "false")]).unwrap().codex_oauth);
        assert!(cfg(&[("SATURN_CODEX_OAUTH", "1")]).unwrap().codex_oauth);
        assert!(cfg(&[("SATURN_CODEX_OAUTH", "yes")]).unwrap().codex_oauth);
    }

    #[test]
    fn sock_falls_back_to_a_capped_per_user_dir_when_run_dir_is_too_long() {
        let mut c = cfg(&[]).unwrap();
        // The backend rejects an over-long socket path outright.
        c.run_dir = PathBuf::from(format!("/{}/saturn-selfhost", "x".repeat(120)));
        c.uid = u32::MAX;
        let own = format!("saturn-selfhost-{}", u32::MAX);
        for (got, name) in [
            (c.passt_sock(), "passt.sock"),
            (c.gvproxy_vfkit_sock(), "gvproxy-net.sock"),
            (c.gvproxy_api_sock(), "gvproxy-api.sock"),
        ] {
            assert!(got.ends_with(Path::new(&own).join(name)), "{got:?}");
            assert!(got.as_os_str().len() <= SOCK_PATH_MAX);
            let deep = PathBuf::from(format!("/{}", "t".repeat(120)));
            let tmp = Path::new("/tmp").join(&own).join(name);
            assert_eq!(short_sock(&deep, c.uid, name), tmp);
            let short = Path::new("/var/tmp");
            let kept = short.join(&own).join(name);
            assert_eq!(short_sock(short, c.uid, name), kept);
        }
    }

    #[test]
    fn secrets_file_stays_outside_data_dir() {
        // The boot secrets must never land on the guest-visible /data mount.
        let c = cfg(&[("SATURN_HOME", "/mnt/saturn")]).unwrap();
        assert!(!c.secrets_file.starts_with(&c.data_dir));
    }

    #[test]
    fn unparseable_numeric_is_an_error_not_a_silent_default() {
        let err = cfg(&[("SATURN_PORT", "not-a-port")]).unwrap_err();
        assert!(err.to_string().contains("SATURN_PORT"));
    }

    #[test]
    fn zero_valued_knobs_are_rejected() {
        // Parse fine but can't boot — must fail loud at config, not deep in libkrun.
        for (k, needle) in [
            ("SATURN_PORT", "port"),
            ("SATURN_CPUS", "cpus"),
            ("SATURN_MEM_MIB", "mem"),
            ("SATURN_TOOL_ROUNDS", "tool rounds"),
            ("SATURN_MAX_CONCURRENT", "max concurrent"),
            ("SATURN_DATA_SIZE_GIB", "data size"),
        ] {
            let err = cfg(&[(k, "0")]).unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "{k}=0 should name {needle}"
            );
        }
    }

    #[test]
    fn flags_win_over_env() {
        let mut c = cfg(&[("SATURN_PORT", "9000"), ("SATURN_CPUS", "8")]).unwrap();
        c.apply(Overrides {
            port: Some(7000),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.port, 7000, "flag must override env");
        assert_eq!(c.cpus, 8, "untouched knob keeps its env value");
    }

    #[test]
    fn positional_overrides_land_on_their_own_fields() {
        let host = scratch();
        let mut c = cfg(&[]).unwrap();
        c.apply_overrides(
            Some(7001),
            Some("img".into()),
            Some(3),
            Some(1025),
            Some("/d".into()),
            vec![host.to_str().unwrap().to_string()],
            Some(11),
            Some(12),
            Some(13),
            Some(14),
            true,
            Some(Ipv4Addr::new(100, 64, 0, 5)),
        )
        .unwrap();
        assert_eq!(
            (c.port, c.image.as_str(), c.cpus, c.mem_mib),
            (7001, "img", 3, 1025)
        );
        assert_eq!(c.data_dir, PathBuf::from("/d"));
        assert_eq!(c.mounts[0].host, host);
        assert_eq!(
            (c.cap, c.tool_rounds, c.max_concurrent, c.data_size_gib),
            (Some(11), Some(12), Some(13), Some(14))
        );
        assert!(!c.codex_oauth);
        assert_eq!(c.bind, Ipv4Addr::new(100, 64, 0, 5));
    }

    #[test]
    fn zero_flag_overrides_are_rejected() {
        for flag in [
            Overrides {
                port: Some(0),
                ..Default::default()
            },
            Overrides {
                tool_rounds: Some(0),
                ..Default::default()
            },
            Overrides {
                max_concurrent: Some(0),
                ..Default::default()
            },
            Overrides {
                data_size_gib: Some(0),
                ..Default::default()
            },
        ] {
            assert!(cfg(&[]).unwrap().apply(flag).is_err());
        }
    }

    #[test]
    fn env_mounts_are_parsed() {
        let host = scratch();
        let c = cfg(&[("SATURN_MOUNTS", host.to_str().unwrap())]).unwrap();
        assert_eq!(c.mounts.len(), 1);
        assert_eq!(c.mounts[0].host, host);
    }

    #[test]
    fn flag_mounts_win_over_env_mounts() {
        let env_host = scratch();
        let flag_host = scratch();
        let mut c = cfg(&[("SATURN_MOUNTS", env_host.to_str().unwrap())]).unwrap();
        c.apply(Overrides {
            mounts: vec![flag_host.to_str().unwrap().to_string()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.mounts.len(), 1);
        assert_eq!(
            c.mounts[0].host, flag_host,
            "flag mount must replace env mounts"
        );
    }

    #[test]
    fn no_flag_mounts_keeps_env_mounts() {
        let env_host = scratch();
        let mut c = cfg(&[("SATURN_MOUNTS", env_host.to_str().unwrap())]).unwrap();
        c.apply(Overrides::default()).unwrap();
        assert_eq!(c.mounts.len(), 1);
        assert_eq!(c.mounts[0].host, env_host);
    }

    #[test]
    fn no_mounts_by_default() {
        assert!(cfg(&[]).unwrap().mounts.is_empty());
    }

    #[test]
    fn missing_runtime_dir_falls_back_to_temp() {
        let c = Config::resolve(
            Path::new("/home/u"),
            Path::new("/home/u/.config/saturn-selfhost"),
            Path::new("/home/u/.cache/saturn-selfhost"),
            None,
            |_| None,
        )
        .unwrap();
        assert!(c.run_dir.ends_with("saturn-selfhost"));
    }
}
