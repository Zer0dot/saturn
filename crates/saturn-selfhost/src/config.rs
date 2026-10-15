//! Runtime configuration for the self-host launcher.
//!
//! Env-knob driven (`SATURN_*`). The default image is the published ghcr ref —
//! the launcher pulls a prebuilt image; it never builds from source.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::runtime::Mount;

/// Default published image; pulled prebuilt, never built locally.
pub const DEFAULT_IMAGE: &str = "ghcr.io/zer0dot/saturn-tenant:latest";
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
    /// Non-loopback exposes an unauthenticated Saturn to that network.
    pub bind: Ipv4Addr,
    /// Host directory bind-mounted at the guest's `/data` — persists across boots.
    pub data_dir: PathBuf,
    /// Persisted boot secrets, kept OUTSIDE `data_dir` so they never live on the
    /// guest-visible volume.
    pub secrets_file: PathBuf,
    /// Ephemeral run state (guest log); lives under the XDG runtime dir.
    pub run_dir: PathBuf,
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
            image_dir: cache_dir.join("rootfs"),
            image: get("SATURN_IMAGE").unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            cpus: parse_or("SATURN_CPUS", DEFAULT_CPUS, &get)?,
            mem_mib: parse_or("SATURN_MEM_MIB", DEFAULT_MEM_MIB, &get)?,
            mounts,
            rust_log: get("RUST_LOG"),
            external_base_url: get("SATURN_API__EXTERNAL_BASE_URL")
                .map(|raw| canonical_external_base_url(&raw))
                .transpose()?,
            cap: match get("SATURN_CAP") {
                None => None,
                Some(raw) => Some(raw.parse().map_err(|e| {
                    anyhow::anyhow!("SATURN_CAP={raw:?} is not a valid value: {e}")
                })?),
            },
            tool_rounds: match get("SATURN_TOOL_ROUNDS") {
                None => None,
                Some(raw) => Some(raw.parse().map_err(|e| {
                    anyhow::anyhow!("SATURN_TOOL_ROUNDS={raw:?} is not a valid value: {e}")
                })?),
            },
            max_concurrent: match get("SATURN_MAX_CONCURRENT") {
                None => None,
                Some(raw) => Some(raw.parse().map_err(|e| {
                    anyhow::anyhow!("SATURN_MAX_CONCURRENT={raw:?} is not a valid value: {e}")
                })?),
            },
            data_size_gib: match get("SATURN_DATA_SIZE_GIB") {
                None => None,
                Some(raw) => Some(raw.parse().map_err(|e| {
                    anyhow::anyhow!("SATURN_DATA_SIZE_GIB={raw:?} is not a valid value: {e}")
                })?),
            },
            // On unless explicitly disabled; the boot-time port probe is the
            // other gate.
            codex_oauth: !matches!(get("SATURN_CODEX_OAUTH").as_deref(), Some("0" | "false")),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Apply CLI flag overrides (each wins over the env/default it replaces),
    /// then re-validate — a `--port 0` is as invalid as `SATURN_PORT=0`.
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
        // Flag-only opt-out: absent means "leave the env/default alone".
        if no_codex_oauth {
            self.codex_oauth = false;
        }
        if let Some(p) = port {
            self.port = p;
        }
        if let Some(b) = bind {
            self.bind = b;
        }
        if cap.is_some() {
            self.cap = cap;
        }
        if tool_rounds.is_some() {
            self.tool_rounds = tool_rounds;
        }
        if max_concurrent.is_some() {
            self.max_concurrent = max_concurrent;
        }
        if data_size_gib.is_some() {
            self.data_size_gib = data_size_gib;
        }
        if let Some(i) = image {
            self.image = i;
        }
        if let Some(c) = cpus {
            self.cpus = c;
        }
        if let Some(m) = mem_mib {
            self.mem_mib = m;
        }
        if let Some(d) = data_dir {
            self.data_dir = d;
        }
        // Flag wins over env: any `--mount` replaces the SATURN_MOUNTS list whole.
        if !mounts.is_empty() {
            self.mounts = mounts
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

    /// passt control-socket path. A unix socket path has a hard `sun_path` cap;
    /// the XDG run dir is normally short (`/run/user/<uid>/…`), but a deep
    /// `XDG_RUNTIME_DIR` would overflow it, so fall back to a short per-user
    /// path under the temp dir when the run-dir path would be too long.
    pub fn passt_sock(&self) -> PathBuf {
        sock_within_cap(
            self.run_dir.join("passt.sock"),
            std::env::temp_dir(),
            &format!("saturn-selfhost-{}.sock", sock_uid()),
        )
    }

    /// gvproxy pidfile path — same lifecycle role as [`Self::passt_pid_file`],
    /// for the macOS network backend.
    pub fn gvproxy_pid_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.pid")
    }

    /// gvproxy's unixgram vfkit socket — the net device endpoint libkrun sends
    /// guest frames to. Capped like [`Self::passt_sock`].
    pub fn gvproxy_vfkit_sock(&self) -> PathBuf {
        sock_within_cap(
            self.run_dir.join("gvproxy-net.sock"),
            std::env::temp_dir(),
            &format!("saturn-selfhost-{}-net.sock", sock_uid()),
        )
    }

    /// gvproxy's control API socket — carries the host->guest port-forward
    /// expose request. Capped like [`Self::passt_sock`].
    pub fn gvproxy_api_sock(&self) -> PathBuf {
        sock_within_cap(
            self.run_dir.join("gvproxy-api.sock"),
            std::env::temp_dir(),
            &format!("saturn-selfhost-{}-api.sock", sock_uid()),
        )
    }

    /// Generated gvproxy stack config (suppresses its guest->host conveniences).
    pub fn gvproxy_config_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.yaml")
    }

    /// gvproxy log path — kept off the truncated console log like
    /// [`Self::passt_log_file`].
    pub fn gvproxy_log_file(&self) -> PathBuf {
        self.run_dir.join("gvproxy.log")
    }

    /// The `0700` boot-share dir under the tmpfs run dir. Holds only the `0600`
    /// guest env file, delivered over a dedicated virtio-fs share so the secrets
    /// never ride the guest kernel cmdline. Rewritten each `up`.
    pub fn boot_dir(&self) -> PathBuf {
        self.run_dir.join("boot")
    }

    /// The `/data` filesystem image — a guest-owned ext4 block device, so the
    /// guest's `agent` user can own files without a host subuid range. Lives in
    /// `data_dir` (which persists across boots).
    pub fn data_image(&self) -> PathBuf {
        self.data_dir.join("data.img")
    }

    /// The `0600` boot-env ext4 image (macOS only) — the block-device carrier for
    /// the secret env when virtio-fs can't (HVF attaches only the root fs tag).
    /// Rebuilt from [`Self::boot_dir`] each `up`, removed after health. Ephemeral,
    /// so it lives in the run dir, not `data_dir` — but note that on macOS (its
    /// only user) the run dir is a disk-backed temp dir, not tmpfs, so the plaintext
    /// image does touch host disk between build and post-health removal.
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

/// The current uid for a per-user temp-fallback socket name; `0` where unavailable
/// (the socket is still unique per boot via the fixed `saturn-selfhost` basename).
fn sock_uid() -> u32 {
    // SAFETY: getuid has no failure mode and no memory effects.
    #[cfg(unix)]
    {
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Keep a backend socket under the unix-socket path cap: use `preferred` when it
/// fits, else the short `<tmp>/<fallback_name>`. Pure for testing.
fn sock_within_cap(preferred: PathBuf, tmp: PathBuf, fallback_name: &str) -> PathBuf {
    if preferred.as_os_str().len() <= SOCK_PATH_MAX {
        return preferred;
    }
    tmp.join(fallback_name)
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

/// Parse a numeric env override, or fall back to `default`. An *present but
/// unparseable* value is a hard error — silently defaulting a typo'd port would
/// boot on the wrong port and look like a hang.
fn parse_or<T>(key: &str, default: T, get: &impl Fn(&str) -> Option<String>) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match get(key) {
        None => Ok(default),
        Some(raw) => raw
            .parse()
            .map_err(|e| anyhow::anyhow!("{key}={raw:?} is not a valid value: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            "tenant.test",
            "ftp://tenant.test",
            "https://user:secret@tenant.test",
            "https://tenant.test/path",
            "https://tenant.test/path/..",
            "https://tenant.test/.",
            "https://tenant.test\\path",
            "https://tenant.test?q=secret",
            "https://tenant.test#secret",
            "https://ten\nant.test",
            "https://tenant_bad.test",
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
            c.log_file(),
            PathBuf::from("/run/user/1000/saturn-selfhost/vm.log")
        );
        assert_eq!(
            c.image_dir,
            PathBuf::from("/home/u/.cache/saturn-selfhost/rootfs")
        );
        // passt lifecycle files live in the (short) run dir alongside vm.pid.
        assert_eq!(
            c.passt_pid_file(),
            PathBuf::from("/run/user/1000/saturn-selfhost/passt.pid")
        );
        assert_eq!(
            c.passt_sock(),
            PathBuf::from("/run/user/1000/saturn-selfhost/passt.sock")
        );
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
            ("SATURN_IMAGE", "ghcr.io/zer0dot/saturn-tenant:abc123"),
            ("SATURN_CPUS", "8"),
            ("SATURN_MEM_MIB", "8192"),
        ])
        .unwrap();
        assert_eq!(c.port, 9000);
        assert_eq!(c.data_dir, PathBuf::from("/mnt/saturn"));
        assert_eq!(c.image, "ghcr.io/zer0dot/saturn-tenant:abc123");
        assert_eq!(c.cpus, 8);
        assert_eq!(c.mem_mib, 8192);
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
    fn cap_parses_from_env_and_flag_wins() {
        assert_eq!(cfg(&[]).unwrap().cap, None);
        assert_eq!(cfg(&[("SATURN_CAP", "30")]).unwrap().cap, Some(30));
        assert!(cfg(&[("SATURN_CAP", "lots")]).is_err());

        let mut c = cfg(&[("SATURN_CAP", "30")]).unwrap();
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            Some(20),
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(c.cap, Some(20));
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
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            None,
            false,
            Some(Ipv4Addr::new(100, 64, 0, 5)),
        )
        .unwrap();
        assert_eq!(c.bind, Ipv4Addr::new(100, 64, 0, 5));
    }

    #[test]
    fn app_url_uses_localhost_for_loopback_and_unspecified_bind() {
        let mut c = cfg(&[]).unwrap();
        c.port = 9000;
        assert_eq!(c.app_url(), "http://localhost:9000");
        c.bind = Ipv4Addr::UNSPECIFIED;
        assert_eq!(c.app_url(), "http://localhost:9000");
    }

    #[test]
    fn app_url_stays_localhost_for_a_non_loopback_bind() {
        let mut c = cfg(&[]).unwrap();
        c.port = 9000;
        c.bind = Ipv4Addr::new(100, 64, 0, 5);
        assert_eq!(c.app_url(), "http://localhost:9000");
    }

    #[test]
    fn tool_rounds_parses_from_env_and_flag_wins() {
        assert_eq!(cfg(&[]).unwrap().tool_rounds, None);
        assert_eq!(
            cfg(&[("SATURN_TOOL_ROUNDS", "250")]).unwrap().tool_rounds,
            Some(250)
        );
        assert!(cfg(&[("SATURN_TOOL_ROUNDS", "lots")]).is_err());

        let mut c = cfg(&[("SATURN_TOOL_ROUNDS", "250")]).unwrap();
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            Some(500),
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(c.tool_rounds, Some(500));
    }

    #[test]
    fn zero_tool_rounds_flag_is_rejected() {
        let mut c = cfg(&[]).unwrap();
        assert!(c
            .apply_overrides(
                None,
                None,
                None,
                None,
                None,
                vec![],
                None,
                Some(0),
                None,
                None,
                false,
                None
            )
            .is_err());
    }

    #[test]
    fn max_concurrent_parses_from_env_and_flag_wins() {
        assert_eq!(cfg(&[]).unwrap().max_concurrent, None);
        assert_eq!(
            cfg(&[("SATURN_MAX_CONCURRENT", "10")])
                .unwrap()
                .max_concurrent,
            Some(10)
        );
        assert!(cfg(&[("SATURN_MAX_CONCURRENT", "lots")]).is_err());

        let mut c = cfg(&[("SATURN_MAX_CONCURRENT", "10")]).unwrap();
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            Some(25),
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(c.max_concurrent, Some(25));
        // Positional-arg transposition guard: sibling knobs must stay untouched.
        assert_eq!(c.cap, None);
        assert_eq!(c.tool_rounds, None);
        assert_eq!(c.data_size_gib, None);
        assert_eq!(c.bind, Ipv4Addr::LOCALHOST);
    }

    #[test]
    fn zero_max_concurrent_flag_is_rejected() {
        let mut c = cfg(&[]).unwrap();
        assert!(c
            .apply_overrides(
                None,
                None,
                None,
                None,
                None,
                vec![],
                None,
                None,
                Some(0),
                None,
                false,
                None
            )
            .is_err());
    }

    #[test]
    fn data_size_parses_from_env_and_flag_wins() {
        assert_eq!(cfg(&[]).unwrap().data_size_gib, None);
        assert_eq!(
            cfg(&[("SATURN_DATA_SIZE_GIB", "32")])
                .unwrap()
                .data_size_gib,
            Some(32)
        );
        assert!(cfg(&[("SATURN_DATA_SIZE_GIB", "lots")]).is_err());

        let mut c = cfg(&[("SATURN_DATA_SIZE_GIB", "32")]).unwrap();
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            Some(64),
            false,
            None,
        )
        .unwrap();
        assert_eq!(c.data_size_gib, Some(64));
    }

    /// The flag frees host :1455 for the `codex` CLI; absent must not force it
    /// back on over an env opt-out.
    #[test]
    fn no_codex_oauth_flag_overrides_the_default_and_absence_preserves_env() {
        let mut c = cfg(&[]).unwrap();
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            None,
            true,
            None,
        )
        .unwrap();
        assert!(!c.codex_oauth);

        let mut off = cfg(&[("SATURN_CODEX_OAUTH", "0")]).unwrap();
        off.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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
    fn zero_data_size_flag_is_rejected() {
        let mut c = cfg(&[]).unwrap();
        assert!(c
            .apply_overrides(
                None,
                None,
                None,
                None,
                None,
                vec![],
                None,
                None,
                None,
                Some(0),
                false,
                None
            )
            .is_err());
    }

    #[test]
    fn sock_falls_back_to_tmp_when_run_dir_is_too_long() {
        // A short run dir keeps the socket beside the pidfile.
        let short = PathBuf::from("/run/user/1000/saturn-selfhost/passt.sock");
        assert_eq!(
            sock_within_cap(
                short.clone(),
                PathBuf::from("/tmp"),
                "saturn-selfhost-1000.sock"
            ),
            short
        );
        // A run dir that would overflow sun_path falls back to a short per-user
        // temp path — the backend rejects an over-long socket path outright.
        let long_dir = PathBuf::from(format!("/{}/saturn-selfhost", "x".repeat(120)));
        let got = sock_within_cap(
            long_dir.join("passt.sock"),
            PathBuf::from("/tmp"),
            "saturn-selfhost-1000.sock",
        );
        assert_eq!(got, PathBuf::from("/tmp/saturn-selfhost-1000.sock"));
        assert!(got.as_os_str().len() <= SOCK_PATH_MAX);
    }

    #[test]
    fn gvproxy_paths_live_in_the_run_dir() {
        let c = cfg(&[]).unwrap();
        assert_eq!(
            c.gvproxy_pid_file(),
            PathBuf::from("/run/user/1000/saturn-selfhost/gvproxy.pid")
        );
        assert_eq!(
            c.gvproxy_vfkit_sock(),
            PathBuf::from("/run/user/1000/saturn-selfhost/gvproxy-net.sock")
        );
        assert_eq!(
            c.gvproxy_api_sock(),
            PathBuf::from("/run/user/1000/saturn-selfhost/gvproxy-api.sock")
        );
        assert_eq!(
            c.gvproxy_config_file(),
            PathBuf::from("/run/user/1000/saturn-selfhost/gvproxy.yaml")
        );
    }

    #[test]
    fn gvproxy_sock_fallbacks_are_distinct_and_capped() {
        // The two gvproxy sockets must never collide with each other (or passt's)
        // in the temp-dir fallback, and both must respect the sun_path cap.
        let long_dir = PathBuf::from(format!("/{}/saturn-selfhost", "x".repeat(120)));
        let net = sock_within_cap(
            long_dir.join("gvproxy-net.sock"),
            PathBuf::from("/tmp"),
            "saturn-selfhost-1000-net.sock",
        );
        let api = sock_within_cap(
            long_dir.join("gvproxy-api.sock"),
            PathBuf::from("/tmp"),
            "saturn-selfhost-1000-api.sock",
        );
        assert_ne!(net, api);
        assert!(net.as_os_str().len() <= SOCK_PATH_MAX);
        assert!(api.as_os_str().len() <= SOCK_PATH_MAX);
    }

    #[test]
    fn backend_logs_are_distinct_from_the_truncated_console_log() {
        // libkrun truncates the console log at VM start; a backend sharing it
        // would lose its pre-boot startup lines.
        let c = cfg(&[]).unwrap();
        assert_ne!(c.passt_log_file(), c.log_file());
        assert_ne!(c.gvproxy_log_file(), c.log_file());
        assert_ne!(c.passt_log_file(), c.gvproxy_log_file());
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
        c.apply_overrides(
            Some(7000),
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
        assert_eq!(c.port, 7000, "flag must override env");
        assert_eq!(c.cpus, 8, "untouched knob keeps its env value");
    }

    #[test]
    fn zero_flag_override_is_rejected() {
        let mut c = cfg(&[]).unwrap();
        assert!(c
            .apply_overrides(
                Some(0),
                None,
                None,
                None,
                None,
                vec![],
                None,
                None,
                None,
                None,
                false,
                None
            )
            .is_err());
    }

    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("saturn-cfg-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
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
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![flag_host.to_str().unwrap().to_string()],
            None,
            None,
            None,
            None,
            false,
            None,
        )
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
        c.apply_overrides(
            None,
            None,
            None,
            None,
            None,
            vec![],
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap();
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
