//! Runtime configuration for the self-host launcher.
//!
//! Mirrors the env knobs of the `selfhost/saturn-selfhost` reference script, the
//! behavioral spec for this binary. One deliberate divergence: the default image
//! is the published ghcr ref (this binary *pulls* a prebuilt image) rather than a
//! locally-built `localhost/...` tag (the script builds from source).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::runtime::Mount;

/// Default published image. The self-host binary pulls this; it does not build
/// from source the way the reference script does.
pub const DEFAULT_IMAGE: &str = "ghcr.io/zer0dot/saturn-tenant:latest";
const DEFAULT_PORT: u16 = 8080;
const DEFAULT_CPUS: u32 = 4;
const DEFAULT_MEM_MIB: u32 = 4096;
/// Fixed microVM name — single-instance per host, like the reference script.
pub const VM_NAME: &str = "saturn";

/// Fully-resolved launcher configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Host port forwarded to the guest's `:8080` (Caddy).
    pub port: u16,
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
            data_dir,
            secrets_file: config_dir.join("secrets.env"),
            run_dir,
            image_dir: cache_dir.join("rootfs"),
            image: get("SATURN_IMAGE").unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            cpus: parse_or("SATURN_CPUS", DEFAULT_CPUS, &get)?,
            mem_mib: parse_or("SATURN_MEM_MIB", DEFAULT_MEM_MIB, &get)?,
            mounts,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Apply CLI flag overrides (each wins over the env/default it replaces),
    /// then re-validate — a `--port 0` is as invalid as `SATURN_PORT=0`.
    pub fn apply_overrides(
        &mut self,
        port: Option<u16>,
        image: Option<String>,
        cpus: Option<u32>,
        mem_mib: Option<u32>,
        data_dir: Option<PathBuf>,
        mounts: Vec<String>,
    ) -> Result<()> {
        if let Some(p) = port {
            self.port = p;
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
        if self.port == 0 {
            anyhow::bail!("port must be 1-65535, got 0 (SATURN_PORT / --port)");
        }
        if self.cpus == 0 {
            anyhow::bail!("cpus must be >= 1, got 0 (SATURN_CPUS / --cpus)");
        }
        if self.mem_mib == 0 {
            anyhow::bail!("mem must be >= 1 MiB, got 0 (SATURN_MEM_MIB / --mem)");
        }
        Ok(())
    }

    /// Guest console log path.
    pub fn log_file(&self) -> PathBuf {
        self.run_dir.join("vm.log")
    }

    /// VM pidfile path — records the booted guest's PID for lifecycle commands.
    pub fn pid_file(&self) -> PathBuf {
        self.run_dir.join("vm.pid")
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
    fn defaults_when_env_empty() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.port, 8080);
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
        c.apply_overrides(Some(7000), None, None, None, None, vec![])
            .unwrap();
        assert_eq!(c.port, 7000, "flag must override env");
        assert_eq!(c.cpus, 8, "untouched knob keeps its env value");
    }

    #[test]
    fn zero_flag_override_is_rejected() {
        let mut c = cfg(&[]).unwrap();
        assert!(c
            .apply_overrides(Some(0), None, None, None, None, vec![])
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
        c.apply_overrides(None, None, None, None, None, vec![])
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
