//! Independent boot/operator secrets persisted outside guest-visible mounts.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

const SESSION_KEY: &str = "SATURN_SESSION__SECRET";
const CREDENTIALS_KEY: &str = "SATURN_CREDENTIALS__KEY";
const OPERATOR_KEY: &str = "SATURN_SELFHOST__OPERATOR_TOKEN";

/// Secrets delivered through the protected guest boot carrier.
#[derive(Clone, PartialEq, Eq)]
pub struct Secrets {
    pub session_secret: String,
    pub credentials_key: String,
    pub operator_token: String,
}

impl Secrets {
    /// Independent 32-byte CSPRNG draws, hex-encoded.
    pub fn generate() -> Result<Secrets> {
        Ok(Secrets {
            session_secret: random_hex32()?,
            credentials_key: random_hex32()?,
            operator_token: random_hex32()?,
        })
    }

    /// Load existing secrets from `path`, or generate + persist a new pair if the
    /// file is absent. Idempotent: once written, every call returns the same pair
    /// so cookies and encrypted credentials keep validating across restarts.
    pub fn ensure(path: &Path) -> Result<Secrets> {
        if path.exists() {
            let mut secrets = Self::load(path)?;
            if secrets.operator_token.is_empty() {
                secrets.operator_token = random_hex32()?;
                secrets.persist(path)?;
            }
            return Ok(secrets);
        }
        let secrets = Self::generate()?;
        secrets.persist(path)?;
        Ok(secrets)
    }

    /// Parse a `KEY=value` env file. Errors if either required key is missing.
    pub fn load(path: &Path) -> Result<Secrets> {
        let body = fs::read_to_string(path)
            .with_context(|| format!("reading secrets file {}", path.display()))?;
        let mut session = None;
        let mut creds = None;
        let mut operator = None;
        for line in body.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match line.split_once('=') {
                Some((SESSION_KEY, v)) => session = Some(v.to_string()),
                Some((CREDENTIALS_KEY, v)) => creds = Some(v.to_string()),
                Some((OPERATOR_KEY, v)) => operator = Some(v.to_string()),
                _ => {}
            }
        }
        Ok(Secrets {
            session_secret: session
                .with_context(|| format!("{SESSION_KEY} missing from {}", path.display()))?,
            credentials_key: creds
                .with_context(|| format!("{CREDENTIALS_KEY} missing from {}", path.display()))?,
            operator_token: match operator {
                Some(v) if v.len() >= 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) => v,
                Some(_) => anyhow::bail!("invalid operator token in {}", path.display()),
                None => String::new(),
            },
        })
    }

    /// Write the pair to `path` as a `KEY=value` env file, `0600`, creating the
    /// parent dir `0700`. Permissions are the whole point — these are long-lived
    /// secrets, not config.
    pub fn persist(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating secrets dir {}", parent.display()))?;
            set_mode(parent, 0o700)?;
        }
        let body = format!(
            "{SESSION_KEY}={}\n{CREDENTIALS_KEY}={}\n{OPERATOR_KEY}={}\n",
            self.session_secret, self.credentials_key, self.operator_token
        );
        write_private(path, body.as_bytes())
    }

    /// As `KEY=value` env pairs for guest injection.
    pub fn as_env(&self) -> [(&'static str, &str); 3] {
        [
            (SESSION_KEY, self.session_secret.as_str()),
            (CREDENTIALS_KEY, self.credentials_key.as_str()),
            (OPERATOR_KEY, self.operator_token.as_str()),
        ]
    }
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets([redacted])")
    }
}

fn random_hex32() -> Result<String> {
    let mut buf = [0u8; 32];
    // getrandom 0.4: `fill` draws from the OS CSPRNG. Errors only on a broken
    // platform RNG, which we surface rather than fall back to anything weaker.
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("OS RNG unavailable: {e}"))?;
    Ok(hex::encode(buf))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting mode {mode:o} on {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Write `bytes` to `path` with no window where the file is readable by anyone
/// but the owner, and no torn file on a mid-write crash: create a sibling temp
/// `0600` *at creation* (not chmod-after, which leaves a umask-readable gap),
/// write, then atomically rename over the target.
#[cfg(unix)]
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("env.tmp");
    // Clear any temp a previous crash left behind so create_new can't trip on it.
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating secrets temp {}", tmp.display()))?;
    f.write_all(bytes)
        .with_context(|| format!("writing secrets temp {}", tmp.display()))?;
    f.sync_all().ok();
    fs::rename(&tmp, path).with_context(|| format!("installing secrets file {}", path.display()))
}

#[cfg(not(unix))]
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).with_context(|| format!("writing secrets file {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique scratch dir per test, no external crate. getrandom gives the suffix
    /// so parallel tests never collide.
    fn scratch() -> std::path::PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("saturn-selfhost-test-{}", hex::encode(s)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn generate_yields_two_distinct_64char_hex() {
        let s = Secrets::generate().unwrap();
        assert_eq!(s.session_secret.len(), 64);
        assert_eq!(s.credentials_key.len(), 64);
        assert!(s.session_secret.chars().all(|c| c.is_ascii_hexdigit()));
        // Independent draws — a generator that reused one buffer would tie them.
        assert_ne!(s.session_secret, s.credentials_key);
        assert_ne!(s.operator_token, s.session_secret);
        assert_ne!(s.operator_token, s.credentials_key);
        assert_eq!(s.operator_token.len(), 64);
        assert!(!format!("{s:?}").contains(&s.operator_token));
    }

    #[test]
    fn ensure_persists_then_reloads_identically() {
        let path = scratch().join("secrets.env");
        let first = Secrets::ensure(&path).unwrap();
        let second = Secrets::ensure(&path).unwrap();
        // Persistence is the invariant: a fresh generate on the second call would
        // invalidate every existing session cookie and stored credential.
        assert_eq!(first, second);
    }

    #[test]
    fn round_trips_through_file() {
        let path = scratch().join("secrets.env");
        let written = Secrets::generate().unwrap();
        written.persist(&path).unwrap();
        assert_eq!(Secrets::load(&path).unwrap(), written);
    }

    #[cfg(unix)]
    #[test]
    fn persisted_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch().join("secrets.env");
        Secrets::ensure(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secrets file must be owner-only");
    }

    #[test]
    fn persist_replaces_existing_atomically() {
        // `update` will re-persist over an existing file; the rename must swap it
        // wholesale and leave no `.env.tmp` behind.
        let dir = scratch();
        let path = dir.join("secrets.env");
        Secrets::generate().unwrap().persist(&path).unwrap();
        let second = Secrets::generate().unwrap();
        second.persist(&path).unwrap();
        assert_eq!(Secrets::load(&path).unwrap(), second);
        assert!(
            !path.with_extension("env.tmp").exists(),
            "temp must not linger"
        );
    }

    #[test]
    fn legacy_secrets_gain_a_durable_independent_operator_token() {
        let path = scratch().join("legacy.env");
        fs::write(
            &path,
            format!(
                "{SESSION_KEY}={}\n{CREDENTIALS_KEY}={}\n",
                "a".repeat(64),
                "b".repeat(64)
            ),
        )
        .unwrap();
        let first = Secrets::ensure(&path).unwrap();
        assert_eq!(first.session_secret, "a".repeat(64));
        assert_eq!(first.credentials_key, "b".repeat(64));
        assert_eq!(Secrets::ensure(&path).unwrap(), first);
        assert_eq!(first.operator_token.len(), 64);
    }

    #[test]
    fn load_errors_when_a_key_is_missing() {
        let path = scratch().join("partial.env");
        fs::write(&path, "SATURN_SESSION__SECRET=abc\n").unwrap();
        let err = Secrets::load(&path).unwrap_err();
        assert!(err.to_string().contains(CREDENTIALS_KEY));
    }
}
