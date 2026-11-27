//! Released native bundles, installed at `<data dir>/native/bundle/<version>`.
//!
//! A release launcher runs the bundle published under its own release tag:
//! fetched on first native `up` (or by `update`), verified against that
//! release's SHA256SUMS like the launcher itself, unpacked beside the target
//! and renamed into place. The newest other installed version is kept for
//! rollback; older ones are pruned.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::native::{Bundle, BUNDLE_ENV};
use crate::selfupdate::{self, parse_version};

/// Where this invocation's native bundle comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `SATURN_NATIVE_BUNDLE`: a locally built bundle, used as-is.
    Env(PathBuf),
    /// The release bundle matching this launcher's version.
    Release(String),
    /// A development launcher: no release bundle can match it.
    Dev,
}

pub fn source(env: Option<&Path>, is_release: bool, version: &str) -> Source {
    match env {
        Some(dir) => Source::Env(dir.to_path_buf()),
        None if is_release && parse_version(version).is_some() => {
            Source::Release(version.trim().to_string())
        }
        None => Source::Dev,
    }
}

pub fn dev_error() -> anyhow::Error {
    anyhow::anyhow!(
        "this is a development launcher with no released native bundle: set \
         {BUNDLE_ENV}=<dir> (./dev.sh builds one), or run the microVM backend with --vm"
    )
}

/// Platforms with a released bundle: those with a released launcher.
const PLATFORMS: [(&str, &str); 2] = [("linux", "x86_64"), ("macos", "aarch64")];

/// Release asset name for a platform, or None where no bundle is published.
pub fn asset_name(version: &str, os: &str, arch: &str) -> Option<String> {
    PLATFORMS
        .contains(&(os, arch))
        .then(|| format!("saturn-native-{version}-{os}-{arch}.tar.gz"))
}

/// Fetches one asset of the release being installed, by file name.
pub type Fetch<'a> = &'a dyn Fn(&str) -> Result<Vec<u8>>;

/// A release asset the server answered 404 for: the release does not exist.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} not found", self.0)
    }
}

impl std::error::Error for NotFound {}

/// Download from GitHub release `selfhost-v<version>`, with self-update's retries.
pub fn release_fetch(version: &str) -> impl Fn(&str) -> Result<Vec<u8>> {
    let tag = format!("{}{version}", selfupdate::TAG_PREFIX);
    move |name: &str| {
        selfupdate::with_retries(3, || selfupdate::download(&tag, name)).map_err(|e| {
            let status = e.downcast_ref::<reqwest::Error>().and_then(|r| r.status());
            if status == Some(reqwest::StatusCode::NOT_FOUND) {
                anyhow::Error::new(NotFound(format!("{tag}/{name}")))
            } else {
                e
            }
        })
    }
}

/// The installed bundle for `version`, downloading and installing it first
/// when absent. `exclusive` means no other launcher or live stack can be
/// using the bundle dir: only then are damaged installs replaced and old
/// versions pruned.
pub fn ensure(
    dir: &Path,
    version: &str,
    os: &str,
    arch: &str,
    fetch: Fetch<'_>,
    exclusive: bool,
) -> Result<Bundle> {
    let target = dir.join(version);
    if target.exists() {
        match Bundle::open(&target) {
            Ok(bundle) => return Ok(bundle),
            Err(e) if exclusive => {
                eprintln!("reinstalling damaged native bundle {version}: {e:#}");
                fs::remove_dir_all(&target)
                    .with_context(|| format!("removing damaged bundle {}", target.display()))?;
            }
            Err(e) => {
                return Err(e).context(format!(
                    "native bundle {version} is damaged; stop Saturn (`saturn down`) and \
                     rerun to reinstall it"
                ))
            }
        }
    }
    let asset = asset_name(version, os, arch).with_context(|| {
        format!(
            "no native bundle is released for {os}-{arch} (only linux-x86_64 and \
             macos-aarch64): build one with ./dev.sh and set {BUNDLE_ENV}=<dir>"
        )
    })?;
    println!("downloading Saturn native bundle {version} ({os}-{arch})…");
    let failed = |name: &str, e: anyhow::Error| -> anyhow::Error {
        if e.downcast_ref::<NotFound>().is_some() {
            return e.context(format!(
                "no native bundle is released for launcher version {version} \
                 ({os}-{arch}): set {BUNDLE_ENV}=<dir> (./dev.sh builds one), or \
                 install a released launcher"
            ));
        }
        let mut msg = format!(
            "could not download {name} for release {}{version} — check your connection \
             and retry",
            selfupdate::TAG_PREFIX
        );
        if let Some((prev, path)) = previous(dir, version) {
            msg.push_str(&format!(
                "; the previously installed bundle {prev} can run meanwhile with \
                 {BUNDLE_ENV}={}",
                path.display()
            ));
        }
        e.context(msg)
    };
    let sums = fetch("SHA256SUMS").map_err(|e| failed("SHA256SUMS", e))?;
    let sums = String::from_utf8(sums).context("SHA256SUMS is not UTF-8")?;
    let want = selfupdate::sha256_from_sums(&sums, &asset)
        .with_context(|| format!("SHA256SUMS has no entry for {asset}"))?;
    let bytes = fetch(&asset).map_err(|e| failed(&asset, e))?;
    selfupdate::verify_sha256(&bytes, &want)
        .with_context(|| format!("refusing native bundle {asset}"))?;
    let bundle = install(dir, version, &bytes)?;
    if exclusive {
        prune_except(dir, version);
    }
    Ok(bundle)
}

/// Unpack into a private sibling staging dir, validate, then rename into
/// place. A concurrent installer winning the rename counts as success.
pub fn install(dir: &Path, version: &str, tgz: &[u8]) -> Result<Bundle> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let target = dir.join(version);
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).context("generating a staging name")?;
    let staged = dir.join(format!(".{version}.new-{}", hex::encode(nonce)));
    fs::create_dir(&staged).with_context(|| format!("creating {}", staged.display()))?;
    let result = selfupdate::unpack_stripped(tgz, &staged)
        .and_then(|()| Bundle::open(&staged).map(|_| ()))
        .context("downloaded native bundle is not a valid bundle")
        .and_then(|()| match fs::rename(&staged, &target) {
            Ok(()) => Ok(()),
            Err(_) if Bundle::open(&target).is_ok() => Ok(()),
            Err(e) => Err(e).with_context(|| format!("installing bundle at {}", target.display())),
        });
    if staged.exists() {
        let _ = fs::remove_dir_all(&staged);
    }
    result?;
    selfupdate::fsync_parent(&target);
    Bundle::open(&target)
}

fn installed(dir: &Path) -> Vec<((u64, u64, u64), String)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            Some((parse_version(&name)?, name))
        })
        .collect();
    out.sort();
    out
}

/// Newest valid installed bundle other than `version`.
fn previous(dir: &Path, version: &str) -> Option<(String, PathBuf)> {
    installed(dir)
        .into_iter()
        .rev()
        .filter(|(_, name)| name != version)
        .find_map(|(_, name)| {
            let path = dir.join(&name);
            Bundle::open(&path).ok().map(|_| (name, path))
        })
}

/// Keep `version` plus the newest other installed version, and sweep staging
/// dirs crashed installs left; best-effort.
fn prune_except(dir: &Path, version: &str) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(".new-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let keep_prev = previous(dir, version).map(|(name, _)| name);
    for (_, name) in installed(dir) {
        if name != version && Some(&name) != keep_prev.as_ref() {
            let _ = fs::remove_dir_all(dir.join(&name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("selfhost-bundles-test-{}", hex::encode(s)));
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn tgz(top: &str, entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, data, mode) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            b.append_data(&mut h, format!("{top}/{path}"), *data)
                .unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    fn bundle_tgz(version: &str, marker: &[u8]) -> Vec<u8> {
        tgz(
            &format!("saturn-native-{version}-linux-x86_64"),
            &[
                ("bin/saturn", marker, 0o755),
                ("bin/saturn-app-server", b"#!/bin/sh\n", 0o755),
                ("bin/caddy", b"#!/bin/sh\n", 0o755),
                ("web/index.html", b"<!doctype html>", 0o644),
                ("saturn.native.toml", b"[api]\n", 0o644),
            ],
        )
    }

    fn sums(asset: &str, bytes: &[u8]) -> Vec<u8> {
        format!("{}  {asset}\n", hex::encode(Sha256::digest(bytes))).into_bytes()
    }

    /// A release serving `bytes` as `asset`, listed in SHA256SUMS as `listed`.
    fn release(asset: String, listed: Vec<u8>, bytes: Vec<u8>) -> impl Fn(&str) -> Result<Vec<u8>> {
        move |name: &str| {
            if name == "SHA256SUMS" {
                Ok(sums(&asset, &listed))
            } else if name == asset {
                Ok(bytes.clone())
            } else {
                anyhow::bail!("404 {name}")
            }
        }
    }

    fn no_staging(dir: &Path) -> bool {
        fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .all(|e| !e.file_name().to_string_lossy().starts_with('.'))
            })
            .unwrap_or(true)
    }

    fn asset(v: &str) -> String {
        asset_name(v, "linux", "x86_64").unwrap()
    }

    #[test]
    fn source_prefers_env_then_release_version_and_refuses_dev_builds() {
        let dir = Path::new("/b");
        assert_eq!(
            source(Some(dir), false, "dev"),
            Source::Env(dir.to_path_buf())
        );
        assert_eq!(source(None, true, "0.3.1"), Source::Release("0.3.1".into()));
        assert_eq!(source(None, false, "0.3.1"), Source::Dev);
        assert_eq!(source(None, true, "candidate-abc"), Source::Dev);
        assert!(dev_error().to_string().contains(BUNDLE_ENV));
    }

    #[test]
    fn asset_names_cover_exactly_the_published_platforms() {
        assert_eq!(
            asset_name("1.2.3", "linux", "x86_64").as_deref(),
            Some("saturn-native-1.2.3-linux-x86_64.tar.gz")
        );
        assert_eq!(asset_name("1.2.3", "linux", "aarch64"), None);
        assert_eq!(
            asset_name("1.2.3", "macos", "aarch64").as_deref(),
            Some("saturn-native-1.2.3-macos-aarch64.tar.gz")
        );
        assert_eq!(asset_name("1.2.3", "macos", "x86_64"), None);
        assert_eq!(asset_name("1.2.3", "freebsd", "x86_64"), None);
    }

    #[test]
    fn ensure_installs_the_launchers_own_version_and_reuses_it() {
        let dir = scratch();
        let good = bundle_tgz("0.3.0", b"v030");
        let other = bundle_tgz("0.4.0", b"v040");
        install(&dir, "0.4.0", &other).unwrap();
        let fetch = release(asset("0.3.0"), good.clone(), good);
        let b = ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, true).unwrap();
        assert_eq!(b.root, dir.join("0.3.0"));
        assert_eq!(fs::read(b.saturn()).unwrap(), b"v030");
        let mode = fs::metadata(b.saturn()).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);

        let offline = |_: &str| -> Result<Vec<u8>> { anyhow::bail!("offline") };
        let again = ensure(&dir, "0.3.0", "linux", "x86_64", &offline, true).unwrap();
        assert_eq!(again.root, dir.join("0.3.0"));
    }

    #[test]
    fn checksum_mismatch_is_refused_and_installs_nothing() {
        let dir = scratch();
        let listed = bundle_tgz("0.3.0", b"real");
        let served = bundle_tgz("0.3.0", b"tampered");
        let fetch = release(asset("0.3.0"), listed, served);
        let err = ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, true).unwrap_err();
        assert!(format!("{err:#}").contains("checksum mismatch"), "{err:#}");
        assert!(!dir.join("0.3.0").exists());
        assert!(no_staging(&dir));
    }

    #[test]
    fn missing_sums_entry_aborts_before_the_bundle_download() {
        let dir = scratch();
        let bytes = bundle_tgz("0.3.0", b"x");
        let fetched = RefCell::new(Vec::<String>::new());
        let fetch = |name: &str| -> Result<Vec<u8>> {
            fetched.borrow_mut().push(name.into());
            Ok(if name == "SHA256SUMS" {
                sums("saturn-x86_64.tar.gz", &bytes)
            } else {
                bytes.clone()
            })
        };
        let err = ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, true).unwrap_err();
        assert!(err.to_string().contains("no entry for"), "{err:#}");
        assert_eq!(*fetched.borrow(), vec!["SHA256SUMS".to_string()]);
    }

    #[test]
    fn offline_errors_name_the_release_and_the_previous_bundle() {
        let dir = scratch();
        let offline = |_: &str| -> Result<Vec<u8>> { anyhow::bail!("dns error") };
        let err = ensure(&dir, "0.3.0", "linux", "x86_64", &offline, true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("selfhost-v0.3.0") && msg.contains("check your connection"));
        assert!(
            msg.contains("dns error") && !msg.contains(BUNDLE_ENV),
            "{msg}"
        );

        install(&dir, "0.2.9", &bundle_tgz("0.2.9", b"old")).unwrap();
        let msg = format!(
            "{:#}",
            ensure(&dir, "0.3.0", "linux", "x86_64", &offline, true).unwrap_err()
        );
        let prev = dir.join("0.2.9");
        assert!(
            msg.contains(&format!("{BUNDLE_ENV}={}", prev.display())),
            "{msg}"
        );
    }

    #[test]
    fn unpublished_platform_is_refused_without_fetching() {
        let dir = scratch();
        let fetch = |_: &str| -> Result<Vec<u8>> { panic!("must not fetch") };
        let err = ensure(&dir, "0.3.0", "linux", "aarch64", &fetch, true).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("linux-aarch64") && msg.contains(BUNDLE_ENV),
            "{msg}"
        );
    }

    #[test]
    fn invalid_payload_is_swept_and_keeps_the_installed_versions() {
        let dir = scratch();
        install(&dir, "0.2.0", &bundle_tgz("0.2.0", b"prev")).unwrap();
        let broken = tgz("saturn-native", &[("bin/saturn", b"x", 0o755)]);
        let err = install(&dir, "0.3.0", &broken).unwrap_err();
        assert!(format!("{err:#}").contains("missing executable"), "{err:#}");
        assert!(!dir.join("0.3.0").exists());
        assert!(no_staging(&dir));
        assert_eq!(fs::read(dir.join("0.2.0/bin/saturn")).unwrap(), b"prev");
    }

    #[test]
    fn a_damaged_install_is_reinstalled() {
        let dir = scratch();
        install(&dir, "0.3.0", &bundle_tgz("0.3.0", b"first")).unwrap();
        fs::remove_file(dir.join("0.3.0/bin/caddy")).unwrap();
        let good = bundle_tgz("0.3.0", b"second");
        let fetch = release(asset("0.3.0"), good.clone(), good);
        let b = ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, true).unwrap();
        assert_eq!(fs::read(b.saturn()).unwrap(), b"second");
    }

    #[test]
    fn install_keeps_one_previous_version_for_rollback() {
        let dir = scratch();
        for v in ["0.1.0", "0.2.0", "0.10.0"] {
            install(&dir, v, &bundle_tgz(v, v.as_bytes())).unwrap();
        }
        fs::create_dir_all(dir.join("not-a-version")).unwrap();
        let next = bundle_tgz("0.11.0", b"new");
        let fetch = release(asset("0.11.0"), next.clone(), next);
        ensure(&dir, "0.11.0", "linux", "x86_64", &fetch, true).unwrap();
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["0.10.0", "0.11.0", "not-a-version"]);

        let fetch = |_: &str| -> Result<Vec<u8>> { panic!("rollback must not fetch") };
        let back = ensure(&dir, "0.10.0", "linux", "x86_64", &fetch, true).unwrap();
        assert_eq!(fs::read(back.saturn()).unwrap(), b"0.10.0");
    }

    #[test]
    fn prune_is_skipped_when_asked() {
        let dir = scratch();
        for v in ["0.1.0", "0.2.0"] {
            install(&dir, v, &bundle_tgz(v, b"x")).unwrap();
        }
        let next = bundle_tgz("0.3.0", b"new");
        let fetch = release(asset("0.3.0"), next.clone(), next);
        ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, false).unwrap();
        assert!(dir.join("0.1.0").exists());
    }

    #[test]
    fn a_damaged_install_is_left_alone_without_exclusive_access() {
        let dir = scratch();
        install(&dir, "0.3.0", &bundle_tgz("0.3.0", b"first")).unwrap();
        fs::remove_file(dir.join("0.3.0/bin/caddy")).unwrap();
        let fetch = |_: &str| -> Result<Vec<u8>> { panic!("must not fetch") };
        let err = ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, false).unwrap_err();
        assert!(format!("{err:#}").contains("saturn down"), "{err:#}");
        assert_eq!(fs::read(dir.join("0.3.0/bin/saturn")).unwrap(), b"first");
    }

    #[test]
    fn losing_the_install_race_to_a_valid_bundle_succeeds() {
        let dir = scratch();
        install(&dir, "0.3.0", &bundle_tgz("0.3.0", b"winner")).unwrap();
        fs::write(dir.join("0.3.0/extra"), b"non-empty").unwrap();
        let b = install(&dir, "0.3.0", &bundle_tgz("0.3.0", b"loser")).unwrap();
        assert_eq!(fs::read(b.saturn()).unwrap(), b"winner");
        assert!(no_staging(&dir));
    }

    #[test]
    fn stale_staging_dirs_are_swept_only_by_an_exclusive_install() {
        let dir = scratch();
        fs::create_dir_all(dir.join(".0.3.0.new-deadbeef/bin")).unwrap();
        let next = bundle_tgz("0.3.0", b"new");
        let fetch = release(asset("0.3.0"), next.clone(), next);
        ensure(&dir, "0.3.0", "linux", "x86_64", &fetch, false).unwrap();
        assert!(dir.join(".0.3.0.new-deadbeef").exists());
        let next = bundle_tgz("0.4.0", b"new");
        let fetch = release(asset("0.4.0"), next.clone(), next);
        ensure(&dir, "0.4.0", "linux", "x86_64", &fetch, true).unwrap();
        assert!(no_staging(&dir));
    }

    #[test]
    fn an_unreleased_version_says_so_instead_of_blaming_the_network() {
        let dir = scratch();
        let missing =
            |name: &str| -> Result<Vec<u8>> { Err(anyhow::Error::new(NotFound(name.into()))) };
        let msg = format!(
            "{:#}",
            ensure(&dir, "0.2.1", "linux", "x86_64", &missing, true).unwrap_err()
        );
        assert!(msg.contains("no native bundle is released for launcher version 0.2.1"));
        assert!(
            msg.contains(BUNDLE_ENV) && !msg.contains("check your connection"),
            "{msg}"
        );
    }

    fn raw_tgz(
        build: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<Vec<u8>>>),
    ) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        build(&mut b);
        b.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn hostile_bundle_tarballs_are_refused_by_install() {
        let link = |kind: tar::EntryType, path: &'static str, to: &'static str| {
            raw_tgz(move |b| {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(kind);
                h.set_size(0);
                h.set_mode(0o755);
                b.append_link(&mut h, path, to).unwrap();
            })
        };
        let traversal = raw_tgz(|b| {
            let mut h = tar::Header::new_gnu();
            let name = b"saturn-native/../escape";
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
            h.set_size(1);
            h.set_mode(0o755);
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
        });
        let cases = [
            ("traversal", traversal),
            (
                "absolute symlink",
                link(
                    tar::EntryType::Symlink,
                    "saturn-native/bin/saturn",
                    "/bin/sh",
                ),
            ),
            (
                "escaping symlink",
                link(
                    tar::EntryType::Symlink,
                    "saturn-native/bin/saturn",
                    "../../x",
                ),
            ),
            (
                "hard link",
                link(
                    tar::EntryType::Link,
                    "saturn-native/bin/saturn",
                    "etc/passwd",
                ),
            ),
        ];
        for (what, tgz) in cases {
            let outer = scratch();
            let dir = outer.join("bundle");
            assert!(install(&dir, "0.3.0", &tgz).is_err(), "{what} accepted");
            assert!(!dir.join("0.3.0").exists(), "{what}");
            assert!(!outer.join("escape").exists() && !dir.join("escape").exists());
            assert!(no_staging(&dir), "{what} left staging");
        }
    }
}
