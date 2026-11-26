//! Pull the tenant OCI image and unpack it to a bootable rootfs.
//!
//! Pulls layers directly via `oci-client` and applies them — in order,
//! honoring overlay whiteouts — into a plain directory that libkrun boots
//! with `krun_set_root`. No external image toolchain.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use oci_client::client::{ClientConfig, ImageLayer};
use oci_client::manifest::OciDescriptor;
use oci_client::secrets::RegistryAuth;
use oci_client::{manifest, Client, Reference};

/// OCI label carrying the release version, baked in by the image build.
const VERSION_LABEL: &str = "org.opencontainers.image.version";

/// Per-path digest of a rootfs tree: what the seal records and boot re-checks.
type Fingerprint = std::collections::BTreeMap<String, String>;

/// Pull `image_ref` and unpack its layers into `dest` as a rootfs, replacing any
/// existing tree (a re-pull / `update` gets a clean slate, never a stale blend).
/// Records the pulled image's version in `version_file` and returns it.
pub fn pull_and_unpack(image_ref: &str, dest: &Path, version_file: &Path) -> Result<String> {
    pull_sealed(image_ref, dest, version_file).map(|(version, _)| version)
}

/// [`pull_and_unpack`], also returning the fingerprint the new seal records.
fn pull_sealed(image_ref: &str, dest: &Path, version_file: &Path) -> Result<(String, Fingerprint)> {
    // Even a single-platform image from buildx provenance is pushed as an image
    // *index*; resolve the guest platform's manifest instead of guessing.
    //
    // Serial downloads: oci-client's own pulls would otherwise complete layers
    // out of manifest order.
    let config = ClientConfig {
        platform_resolver: Some(Box::new(guest_platform_resolver)),
        max_concurrent_download: 1,
        ..Default::default()
    };
    let client = Client::new(config);
    pull_and_unpack_with_client(image_ref, dest, version_file, &client)
}

fn pull_and_unpack_with_client(
    image_ref: &str,
    dest: &Path,
    version_file: &Path,
    client: &Client,
) -> Result<(String, Fingerprint)> {
    let reference: Reference = image_ref
        .parse()
        .with_context(|| format!("invalid image reference {image_ref:?}"))?;
    let auth = resolve_auth(&reference);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting async runtime")?;

    // Clean slate before fetching: a re-pull / update must never blend new layers
    // onto a stale tree. The version record describes that tree — clear it too.
    if dest.exists() {
        fs::remove_dir_all(dest).with_context(|| format!("clearing {}", dest.display()))?;
    }
    let _ = fs::remove_file(version_file);
    let seal = dest.with_file_name("rootfs-seal.json");
    match fs::remove_file(&seal) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("clearing image seal"),
    }
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;

    let result = rt.block_on(fetch_and_apply(client, &reference, &auth, dest));
    let sealed = finish_unpack(dest, result).with_context(|| format!("pulling {image_ref}"))?;
    fs::write(version_file, &sealed.0)
        .with_context(|| format!("recording image version at {}", version_file.display()))?;
    Ok(sealed)
}

/// Reuse a verified cache, otherwise refresh it once before boot.
pub fn prepare_rootfs(image_ref: &str, dest: &Path, version_file: &Path) -> Result<()> {
    prepare_rootfs_with(image_ref, dest, version_file, pull_sealed)
}

fn prepare_rootfs_with(
    image_ref: &str,
    dest: &Path,
    version_file: &Path,
    pull: impl FnOnce(&str, &Path, &Path) -> Result<(String, Fingerprint)>,
) -> Result<()> {
    if let Err(error) = verify_rootfs(dest) {
        if dest.exists() {
            eprintln!("cached image cannot be verified ({error:#}); pulling {image_ref}…");
        } else {
            println!("pulling {image_ref} (first run)…");
        }
        // Never seal cached bytes: only a complete, digest-verified pull may seal.
        let (version, fingerprint) = pull(image_ref, dest, version_file)
            .with_context(|| format!("refreshing image {image_ref} before boot"))?;
        // The pull hashed this exact tree; check its seal without re-hashing.
        verify_seal(dest, &fingerprint).context("verifying refreshed image before boot")?;
        println!("image unpacked → {} (image {version})", dest.display());
    }
    Ok(())
}

fn finish_unpack(root: &Path, result: Result<String>) -> Result<(String, Fingerprint)> {
    let result = result.and_then(|version| {
        stage_data_mountpoint(root)?;
        Ok((version, seal_rootfs(root)?))
    });
    clear_on_failure(root, result)
}

fn stage_data_mountpoint(root: &Path) -> Result<()> {
    let path = root.join("data");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => bail!("image /data mountpoint is not a directory"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // OCI volume metadata supplies no directory on a read-only guest root.
            fs::create_dir(&path).context("staging image /data mountpoint")
        }
        Err(err) => Err(err).context("checking image /data mountpoint"),
    }
}

fn verify_data_mountpoint(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root.join("data"))
        .context("image /data mountpoint is missing; run `saturn update` before boot")?;
    if !meta.is_dir() {
        bail!("image /data mountpoint is not a directory; run `saturn update` before boot");
    }
    Ok(())
}

fn source_fingerprint(root: &Path) -> Result<Fingerprint> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    fn walk(root: &Path, path: &Path, out: &mut Fingerprint) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        let name = path
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8 image path")?
            .to_string();
        let value = if meta.is_symlink() {
            format!("link:{}:{}", meta.mode(), fs::read_link(path)?.display())
        } else if meta.is_file() {
            let mut hash = Sha256::new();
            let mut file = fs::File::open(path)?;
            let mut buf = [0u8; 65536];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            format!("file:{}:{}", meta.mode(), hex::encode(hash.finalize()))
        } else {
            format!("node:{}:{}", meta.mode(), meta.rdev())
        };
        out.insert(name, value);
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                walk(root, &entry?.path(), out)?;
            }
        }
        Ok(())
    }
    let mut out = Fingerprint::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

fn seal_rootfs(root: &Path) -> Result<Fingerprint> {
    let fingerprint = source_fingerprint(root)?;
    let body = serde_json::to_vec(&fingerprint)?;
    crate::fsutil::write_private_atomic(&root.with_file_name("rootfs-seal.json"), &body)?;
    Ok(fingerprint)
}

fn read_seal(root: &Path) -> Result<Fingerprint> {
    let body = fs::read(root.with_file_name("rootfs-seal.json"))
        .context("image source is unsealed; run `saturn update` before boot")?;
    Ok(serde_json::from_slice(&body)?)
}

pub fn verify_rootfs(root: &Path) -> Result<()> {
    let sealed = read_seal(root)?;
    check_sealed(root, &sealed, &source_fingerprint(root)?)
}

/// Check the on-disk seal records exactly `fingerprint`, without re-hashing.
fn verify_seal(root: &Path, fingerprint: &Fingerprint) -> Result<()> {
    check_sealed(root, &read_seal(root)?, fingerprint)
}

fn check_sealed(root: &Path, sealed: &Fingerprint, actual: &Fingerprint) -> Result<()> {
    if sealed != actual {
        bail!("image source changed; run `saturn update` before boot");
    }
    verify_data_mountpoint(root)
}

/// Pass `result` through, but on `Err` remove the partial, unsealed rootfs.
fn clear_on_failure<T>(dest: &Path, result: Result<T>) -> Result<T> {
    if result.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    result
}

/// Resolve the platform manifest, then fetch each layer's blob in manifest order
/// — streaming bytes through a progress bar — and apply it. Applying in manifest
/// order is the rootfs-correctness invariant: a base layer landing after a higher
/// one would overwrite its files (e.g. the agent user vanishing from /etc/passwd).
/// Returns the image's version (label, else tag, else digest — see
/// `derive_version`).
async fn fetch_and_apply(
    client: &Client,
    reference: &Reference,
    auth: &RegistryAuth,
    dest: &Path,
) -> Result<String> {
    // pull_image_manifest resolves an image index to the running platform's
    // manifest AND caches the bearer token, so the blob pulls below reuse auth.
    let (manifest, digest) = client
        .pull_image_manifest(reference, auth)
        .await
        .context("resolving image manifest")?;
    let label = fetch_version_label(client, reference, &manifest.config).await;

    let total = total_layer_bytes(&manifest.layers);
    let bar = progress_bar(total);

    for layer in &manifest.layers {
        let mut sized = client
            .pull_blob_stream(reference, layer)
            .await
            .with_context(|| format!("opening blob stream for {}", layer.digest))?;
        let mut buf = Vec::with_capacity(layer.size.max(0) as usize);
        while let Some(chunk) = sized.next().await {
            let chunk = chunk.with_context(|| format!("reading blob {}", layer.digest))?;
            bar.inc(chunk.len() as u64);
            buf.extend_from_slice(&chunk);
        }
        let image_layer = ImageLayer {
            data: buf.into(),
            media_type: layer.media_type.clone(),
            annotations: None,
        };
        apply_layer(&image_layer, dest)?;
    }
    bar.finish_and_clear();
    Ok(derive_version(label, reference.tag(), &digest))
}

/// The config blob's version-label value, if it has one. Every failure degrades
/// to `None` — version metadata must never fail an otherwise good pull.
async fn fetch_version_label(
    client: &Client,
    reference: &Reference,
    config: &OciDescriptor,
) -> Option<String> {
    let mut stream = client.pull_blob_stream(reference, config).await.ok()?;
    let mut buf = Vec::with_capacity(config.size.max(0) as usize);
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.ok()?);
    }
    parse_version_label(&buf)
}

/// The version label out of a raw config-blob body; `None` for any malformed or
/// truncated body (a mid-stream error can hand us a JSON prefix).
fn parse_version_label(buf: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(buf).ok()?;
    version_label(&parsed).map(str::to_string)
}

/// The version label from a parsed OCI image config (`.config.Labels`).
fn version_label(config: &serde_json::Value) -> Option<&str> {
    config
        .get("config")?
        .get("Labels")?
        .get(VERSION_LABEL)?
        .as_str()
}

/// Best available version for a pulled image: the version label when the build
/// baked one, else a pinned tag (`selfhost-v` prefix stripped; `latest` names
/// nothing), else the manifest digest's leading hex.
fn derive_version(label: Option<String>, tag: Option<&str>, manifest_digest: &str) -> String {
    if let Some(l) = label.filter(|l| !l.is_empty()) {
        return l;
    }
    if let Some(t) = tag.filter(|t| !t.is_empty() && *t != "latest") {
        return t.strip_prefix("selfhost-v").unwrap_or(t).to_string();
    }
    let hex = manifest_digest
        .strip_prefix("sha256:")
        .unwrap_or(manifest_digest);
    hex.get(..12).unwrap_or(hex).to_string()
}

/// Sum of layer sizes (a negative `size`, which is legal in the descriptor type
/// but never valid, clamps to 0) — the progress-bar total in bytes.
fn total_layer_bytes(layers: &[OciDescriptor]) -> u64 {
    layers.iter().map(|l| l.size.max(0) as u64).sum()
}

/// Saturn-branded progress styling: the planet's pale-gold over a dim track, fill
/// and text in one color (256-color, degrades gracefully on lesser terminals). A
/// typo'd color token would make `with_template` fail and silently drop all
/// styling, so the templates are unit-tested for validity.
const BAR_TEMPLATE: &str =
    "{spinner:.222} {bytes:.222}/{total_bytes:.222} {wide_bar:.222/238} {eta:.222}";
const SPINNER_TEMPLATE: &str = "{spinner:.222} {bytes:.222} downloaded";

/// A byte-style bar when the total is known, a bare spinner otherwise. indicatif's
/// default stderr target auto-hides when stderr is not a TTY, so piped/CI output
/// stays clean without any explicit guard.
fn progress_bar(total: u64) -> ProgressBar {
    if total == 0 {
        let bar = ProgressBar::new_spinner();
        if let Ok(style) = ProgressStyle::with_template(SPINNER_TEMPLATE) {
            bar.set_style(style);
        }
        return bar;
    }
    let bar = ProgressBar::new(total);
    if let Ok(style) = ProgressStyle::with_template(BAR_TEMPLATE) {
        // Default block chars (█) — the thicker bar; only the color is themed.
        bar.set_style(style);
    }
    bar
}

/// Registry credentials as `docker login` left them (plain auths or a credential
/// helper). Anonymous when none — correct for a public image.
fn resolve_auth(reference: &Reference) -> RegistryAuth {
    match docker_credential::get_credential(reference.resolve_registry()) {
        Ok(docker_credential::DockerCredential::UsernamePassword(user, pass)) => {
            RegistryAuth::Basic(user, pass)
        }
        Ok(docker_credential::DockerCredential::IdentityToken(token)) => {
            RegistryAuth::Bearer(token)
        }
        Err(_) => RegistryAuth::Anonymous,
    }
}

/// Apply one layer's tar to `dest`, decompressing per its media type.
fn apply_layer(layer: &ImageLayer, dest: &Path) -> Result<()> {
    let mt = layer.media_type.as_str();
    let data = layer.data.as_ref();
    if is_gzip(mt) {
        let mut gz = flate2::read::GzDecoder::new(data);
        apply_tar(&mut gz, dest)?;
        // Read to EOF so the gzip trailer CRC is still checked past the tar end.
        std::io::copy(&mut gz, &mut std::io::sink()).context("gunzip layer")?;
        Ok(())
    } else if is_tar(mt) {
        apply_tar(data, dest)
    } else {
        // zstd-compressed layers aren't produced by our gzip-default buildx; fail
        // loud rather than write a corrupt rootfs from undecompressed bytes.
        bail!("unsupported layer media type {mt:?} (expected gzip or tar)");
    }
}

fn is_gzip(mt: &str) -> bool {
    mt == manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE
        || mt == manifest::IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE
}

fn is_tar(mt: &str) -> bool {
    mt == manifest::IMAGE_LAYER_MEDIA_TYPE || mt == manifest::IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE
}

/// Apply one layer's tar onto `dest`, honoring OCI overlay whiteouts:
/// `.wh.<name>` deletes `<name>`, `.wh..wh..opq` empties the directory. Regular
/// entries are unpacked via `unpack_in`, which refuses paths escaping `dest`.
fn apply_tar(tar: impl Read, dest: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(tar);
    archive.set_preserve_permissions(true);
    for entry in archive.entries().context("reading layer tar")? {
        let mut entry = entry.context("reading tar entry")?;
        let path = entry.path().context("tar entry path")?.into_owned();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();

        if let Some(stripped) = name.strip_prefix(".wh.") {
            apply_whiteout(dest, &path, stripped)?;
            continue;
        }
        // Overlay semantics: an upper entry replaces whatever a lower layer left
        // at its path (dir-over-dir merges). tar-rs overwrites plain files but
        // hard/symlink entries fail EEXIST, so clear the conflict ourselves.
        clear_conflicting(dest, &path, entry.header().entry_type().is_dir());
        // `unpack_in` returns Ok(false) and skips when the entry path would escape
        // dest (path-traversal guard) — a malicious layer can't write outside.
        entry
            .unpack_in(dest)
            .with_context(|| format!("unpacking {}", path.display()))?;
    }
    Ok(())
}

/// Delete whatever occupies `path` under `dest` so an incoming layer entry can
/// land, keeping dir-over-dir merges. Deletes use the whiteout containment
/// rules: lexical escapes and symlinked-out parents are skipped, not followed.
fn clear_conflicting(dest: &Path, path: &Path, entry_is_dir: bool) {
    let Some(joined) = safe_join(dest, path) else {
        return;
    };
    // Fast path: nothing at the target — the common case for every fresh entry.
    let Ok(meta) = fs::symlink_metadata(&joined) else {
        return;
    };
    if meta.is_dir() && entry_is_dir {
        return;
    }
    let Some(parent) = joined.parent() else {
        return;
    };
    let Some(parent) = contained(dest, parent) else {
        return;
    };
    if let Some(name) = joined.file_name() {
        remove_any(&parent.join(name));
    }
}

fn apply_whiteout(dest: &Path, wh_path: &Path, stripped: &str) -> Result<()> {
    let parent = wh_path.parent().unwrap_or_else(|| Path::new(""));
    // A whiteout's directory part is attacker-controlled. `unpack_in` guards
    // normal entries, but whiteouts bypass it and feed a joined path straight to
    // deletion — so a `../../etc/.wh.shadow` would escape and delete host files.
    // Resolve the parent safely under dest; refuse (skip) anything that climbs out.
    let Some(dir) = safe_join(dest, parent) else {
        return Ok(());
    };
    // `safe_join` only rejects *lexical* escapes. A lower layer could have planted
    // a symlink among `dir`'s components pointing outside the rootfs (`dest/evil ->
    // /`), so deleting through it would still escape. Canonicalize and require the
    // resolved dir to stay within the resolved rootfs before removing anything.
    // A non-existent dir resolves to an error — nothing to delete, so skip.
    let Some(dir) = contained(dest, &dir) else {
        return Ok(());
    };
    if stripped == ".wh..opq" {
        // Opaque marker: a lower layer's contents of this dir are masked. Skip a
        // malformed non-dir target rather than erroring the whole pull.
        if dir.is_dir() {
            for e in fs::read_dir(&dir).with_context(|| format!("opaque {}", dir.display()))? {
                remove_any(&e?.path());
            }
        }
    } else {
        remove_any(&dir.join(stripped));
    }
    Ok(())
}

/// The fully-resolved `dir` iff it exists and stays inside the resolved `dest`
/// (no symlink component climbs out). `None` ⇒ absent or escaping; either way the
/// caller deletes nothing.
fn contained(dest: &Path, dir: &Path) -> Option<PathBuf> {
    let canon_dest = dest.canonicalize().ok()?;
    let canon_dir = dir.canonicalize().ok()?;
    canon_dir.starts_with(&canon_dest).then_some(canon_dir)
}

/// Join `rel` onto `base`, returning `None` if any component would escape `base`
/// (a `..`, an absolute root, or a path prefix). `.` components are ignored.
fn safe_join(base: &Path, rel: &Path) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for c in rel.components() {
        match c {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Resolves against the guest's arch (host `ARCH`, guest is always Linux
/// regardless of host OS) rather than the host's own platform.
fn guest_platform_resolver(entries: &[manifest::ImageIndexEntry]) -> Option<String> {
    select_guest_manifest(entries, std::env::consts::ARCH)
}

fn select_guest_manifest(entries: &[manifest::ImageIndexEntry], host_arch: &str) -> Option<String> {
    use oci_spec::image::{Arch, Os};
    let want = match host_arch {
        "aarch64" => Arch::ARM64,
        "x86_64" => Arch::Amd64,
        _ => return None,
    };
    entries
        .iter()
        .find(|e| {
            e.platform
                .as_ref()
                .is_some_and(|p| p.os == Os::Linux && p.architecture == want)
        })
        .map(|e| e.digest.clone())
}

/// Remove a file, dir, or symlink if present; absence is fine (whiteout for an
/// entry not in any lower layer we've applied).
fn remove_any(p: &Path) {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => {
            let _ = fs::remove_dir_all(p);
        }
        Ok(_) => {
            let _ = fs::remove_file(p);
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_unpack_stages_data_before_sealing_and_keeps_existing_directory() {
        for existing in [false, true] {
            let parent = scratch();
            let root = parent.join("rootfs");
            fs::create_dir(&root).unwrap();
            apply_tar(tar_with(&[("etc/hello", b"trusted")]).as_slice(), &root).unwrap();
            if existing {
                fs::create_dir(root.join("data")).unwrap();
                fs::write(root.join("data/keep"), b"unchanged").unwrap();
            }
            assert_eq!(
                finish_unpack(&root, Ok("candidate".into())).unwrap().0,
                "candidate"
            );
            assert!(fs::symlink_metadata(root.join("data")).unwrap().is_dir());
            assert_eq!(fs::read(root.join("etc/hello")).unwrap(), b"trusted");
            if existing {
                assert_eq!(fs::read(root.join("data/keep")).unwrap(), b"unchanged");
            }
            verify_rootfs(&root).unwrap();
            fs::remove_dir_all(root.join("data")).unwrap();
            assert!(verify_rootfs(&root).is_err());
            fs::remove_dir_all(parent).unwrap();
        }
    }

    #[test]
    fn sealed_cache_without_data_is_rejected_without_mutation() {
        let parent = scratch();
        let root = parent.join("rootfs");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("trusted"), b"unchanged").unwrap();
        seal_rootfs(&root).unwrap();
        let original = source_fingerprint(&root).unwrap();
        let seal = root.with_file_name("rootfs-seal.json");
        let original_seal = fs::read(&seal).unwrap();
        assert!(verify_rootfs(&root).is_err());
        assert_eq!(source_fingerprint(&root).unwrap(), original);
        assert_eq!(fs::read(seal).unwrap(), original_seal);
        assert!(!root.join("data").exists());
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn unsafe_data_mountpoints_are_refused_without_following_or_replacing_them() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        for kind in ["symlink", "dangling", "file", "fifo", "socket"] {
            let parent = scratch();
            let root = parent.join("rootfs");
            let outside = parent.join("outside");
            fs::create_dir(&root).unwrap();
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("keep"), b"untouched").unwrap();
            let path = root.join("data");
            let listener = match kind {
                "symlink" => {
                    symlink(&outside, &path).unwrap();
                    None
                }
                "dangling" => {
                    symlink(parent.join("absent"), &path).unwrap();
                    None
                }
                "file" => {
                    fs::write(&path, b"not a directory").unwrap();
                    None
                }
                "fifo" => {
                    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                    None
                }
                "socket" => Some(UnixListener::bind(&path).unwrap()),
                _ => unreachable!(),
            };
            seal_rootfs(&root).unwrap();
            let original = source_fingerprint(&root).unwrap();
            let seal = root.with_file_name("rootfs-seal.json");
            let original_seal = fs::read(&seal).unwrap();
            assert!(stage_data_mountpoint(&root).is_err(), "{kind}");
            assert!(verify_rootfs(&root).is_err(), "{kind}");
            assert_eq!(source_fingerprint(&root).unwrap(), original, "{kind}");
            assert_eq!(fs::read(&seal).unwrap(), original_seal, "{kind}");
            assert_eq!(fs::read(outside.join("keep")).unwrap(), b"untouched");
            drop(listener);
            fs::remove_dir_all(parent).unwrap();
        }
    }

    #[test]
    fn staging_failure_clears_only_the_fresh_partial_image() {
        use std::os::unix::fs::symlink;
        let parent = scratch();
        let root = parent.join("rootfs");
        let outside = parent.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(root.join("partial"), b"image").unwrap();
        fs::write(outside.join("keep"), b"untouched").unwrap();
        symlink(&outside, root.join("data")).unwrap();
        assert!(finish_unpack(&root, Ok("candidate".into())).is_err());
        assert!(!root.exists());
        assert!(!root.with_file_name("rootfs-seal.json").exists());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"untouched");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn source_seal_rejects_changed_bytes_modes_links_and_unsealed_cache() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).unwrap();
        let parent = std::env::temp_dir().join(format!("source-seal-{}", hex::encode(random)));
        let root = parent.join("rootfs");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("helper"), "trusted").unwrap();
        assert!(verify_rootfs(&root).is_err());
        seal_rootfs(&root).unwrap();
        verify_rootfs(&root).unwrap();
        fs::write(root.join("helper"), "untrusted").unwrap();
        assert!(verify_rootfs(&root).is_err());
        fs::write(root.join("helper"), "trusted").unwrap();
        verify_rootfs(&root).unwrap();
        fs::set_permissions(root.join("helper"), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(verify_rootfs(&root).is_err());
        seal_rootfs(&root).unwrap();
        symlink("/etc", root.join("alias")).unwrap();
        assert!(verify_rootfs(&root).is_err());
        fs::remove_dir_all(parent).unwrap();
    }

    use std::io::Write;

    fn index_entry(
        os: oci_spec::image::Os,
        arch: oci_spec::image::Arch,
        digest: &str,
    ) -> manifest::ImageIndexEntry {
        manifest::ImageIndexEntry {
            media_type: manifest::IMAGE_MANIFEST_MEDIA_TYPE.to_string(),
            digest: digest.to_string(),
            size: 1,
            platform: Some(manifest::Platform {
                architecture: arch,
                os,
                os_version: None,
                os_features: None,
                variant: None,
                features: None,
            }),
            annotations: None,
            artifact_type: None,
        }
    }

    #[test]
    fn guest_resolver_picks_linux_arch_never_host_os() {
        use oci_spec::image::{Arch, Os};
        let entries = vec![
            index_entry(Os::Linux, Arch::Amd64, "sha256:amd"),
            index_entry(Os::Linux, Arch::ARM64, "sha256:arm"),
        ];
        assert_eq!(
            select_guest_manifest(&entries, "aarch64").as_deref(),
            Some("sha256:arm")
        );
        assert_eq!(
            select_guest_manifest(&entries, "x86_64").as_deref(),
            Some("sha256:amd")
        );
        let amd_only = vec![index_entry(Os::Linux, Arch::Amd64, "sha256:amd")];
        assert_eq!(select_guest_manifest(&amd_only, "aarch64"), None);
        assert_eq!(select_guest_manifest(&entries, "riscv64"), None);
    }

    pub(super) fn scratch() -> std::path::PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("selfhost-image-test-{}", hex::encode(s)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Build an in-memory tar from (path, contents) pairs.
    fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    /// Hand-build a ustar archive that may contain `..`/absolute paths — the
    /// `tar` crate's *writer* refuses those, but a malicious image's tar (built by
    /// any tool) can carry them, which is exactly the traversal we defend against.
    fn raw_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data) in entries {
            let mut h = [0u8; 512];
            let nb = name.as_bytes();
            h[..nb.len()].copy_from_slice(nb);
            h[100..108].copy_from_slice(b"0000644\0");
            h[108..116].copy_from_slice(b"0000000\0");
            h[116..124].copy_from_slice(b"0000000\0");
            h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            h[136..148].copy_from_slice(b"00000000000\0");
            h[156] = b'0'; // regular file
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            // Checksum: sum all bytes with the chksum field treated as spaces.
            for b in &mut h[148..156] {
                *b = b' ';
            }
            let sum: u32 = h.iter().map(|&b| b as u32).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend_from_slice(&h);
            out.extend_from_slice(data);
            let pad = (512 - data.len() % 512) % 512;
            out.resize(out.len() + pad, 0);
        }
        out.resize(out.len() + 1024, 0); // two zero blocks end the archive
        out
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    fn layer(media_type: &str, data: Vec<u8>) -> ImageLayer {
        ImageLayer {
            data: data.into(),
            media_type: media_type.to_string(),
            annotations: None,
        }
    }

    #[test]
    fn version_label_reads_oci_config_labels() {
        let cfg = serde_json::json!({
            "config": {"Labels": {"org.opencontainers.image.version": "0.2.0"}}
        });
        assert_eq!(version_label(&cfg), Some("0.2.0"));
        assert_eq!(version_label(&serde_json::json!({"config": {}})), None);
        assert_eq!(version_label(&serde_json::json!({})), None);
        let non_string = serde_json::json!({
            "config": {"Labels": {"org.opencontainers.image.version": 2}}
        });
        assert_eq!(version_label(&non_string), None);
    }

    #[test]
    fn derive_version_prefers_label_then_pinned_tag_then_digest() {
        let d = "sha256:0123456789abcdef";
        assert_eq!(
            derive_version(Some("0.2.0".into()), Some("latest"), d),
            "0.2.0"
        );
        // A pinned release tag reads as its version; other tags pass through.
        assert_eq!(derive_version(None, Some("selfhost-v0.1.2"), d), "0.1.2");
        assert_eq!(derive_version(None, Some("abc123"), d), "abc123");
        // `latest`, no tag, and an empty label all fall to the short digest.
        assert_eq!(derive_version(None, Some("latest"), d), "0123456789ab");
        assert_eq!(derive_version(None, None, d), "0123456789ab");
        assert_eq!(derive_version(Some(String::new()), None, d), "0123456789ab");
        assert_eq!(derive_version(None, Some(""), d), "0123456789ab");
        assert_eq!(derive_version(None, None, "sha256:ab"), "ab");
    }

    #[test]
    fn parse_version_label_degrades_to_none_on_bad_bodies() {
        let good = br#"{"config":{"Labels":{"org.opencontainers.image.version":"0.2.0"}}}"#;
        assert_eq!(parse_version_label(good), Some("0.2.0".into()));
        // Truncated (mid-stream error prefix), garbage, and empty bodies must
        // all read as "no label", never an error that fails the pull.
        assert_eq!(parse_version_label(&good[..30]), None);
        assert_eq!(parse_version_label(b"\x1f\x8b not json"), None);
        assert_eq!(parse_version_label(b""), None);
    }

    #[test]
    fn unpacks_a_plain_tar_layer() {
        let dest = scratch();
        let l = layer(
            manifest::IMAGE_LAYER_MEDIA_TYPE,
            tar_with(&[("etc/hello", b"hi")]),
        );
        apply_layer(&l, &dest).unwrap();
        assert_eq!(fs::read(dest.join("etc/hello")).unwrap(), b"hi");
    }

    #[test]
    fn unpacks_a_gzip_layer() {
        let dest = scratch();
        let l = layer(
            manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE,
            gzip(&tar_with(&[("etc/hello", b"hi")])),
        );
        apply_layer(&l, &dest).unwrap();
        assert_eq!(fs::read(dest.join("etc/hello")).unwrap(), b"hi");
    }

    #[test]
    fn later_layer_overwrites_earlier_file() {
        // The fetch loop applies layers in manifest order, and the rootfs-
        // correctness invariant is last-writer-wins: a later layer must override
        // an earlier one. This is the exact scenario that breaks if the apply
        // sequence is ever reordered — a base layer landing after the layer that
        // `useradd`s the agent would revert /etc/passwd to the agent-less base.
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("etc/passwd", b"root:x:0:0:::")]),
            ),
            &dest,
        )
        .unwrap();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("etc/passwd", b"root:x:0:0:::\nagent:x:1001:1001:::")]),
            ),
            &dest,
        )
        .unwrap();
        assert_eq!(
            fs::read(dest.join("etc/passwd")).unwrap(),
            b"root:x:0:0:::\nagent:x:1001:1001:::",
            "the later layer must win — a reordered apply would corrupt the rootfs"
        );
    }

    fn append_file(b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, path, data).unwrap();
    }

    fn append_link(b: &mut tar::Builder<Vec<u8>>, kind: tar::EntryType, path: &str, target: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_link(&mut h, path, target).unwrap();
    }

    fn append_dir(b: &mut tar::Builder<Vec<u8>>, path: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_data(&mut h, path, &[][..]).unwrap();
    }

    #[test]
    fn hard_link_entry_replaces_lower_layer_file() {
        // dpkg layers ship e.g. `perl5.38.2` as a hard link to `perl` while a
        // lower layer has both as plain files — fs::hard_link EEXISTs unless the
        // conflicting path is cleared first.
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("usr/bin/perl", b"old"), ("usr/bin/perl5.38.2", b"old")]),
            ),
            &dest,
        )
        .unwrap();
        let mut b = tar::Builder::new(Vec::new());
        append_file(&mut b, "usr/bin/perl", b"new");
        append_link(
            &mut b,
            tar::EntryType::Link,
            "usr/bin/perl5.38.2",
            "usr/bin/perl",
        );
        apply_layer(
            &layer(manifest::IMAGE_LAYER_MEDIA_TYPE, b.into_inner().unwrap()),
            &dest,
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("usr/bin/perl5.38.2")).unwrap(), b"new");
    }

    #[test]
    fn symlink_entry_replaces_lower_layer_file() {
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("etc/editor", b"vi"), ("etc/vim", b"vim")]),
            ),
            &dest,
        )
        .unwrap();
        let mut b = tar::Builder::new(Vec::new());
        append_link(&mut b, tar::EntryType::Symlink, "etc/editor", "vim");
        apply_layer(
            &layer(manifest::IMAGE_LAYER_MEDIA_TYPE, b.into_inner().unwrap()),
            &dest,
        )
        .unwrap();
        let meta = fs::symlink_metadata(dest.join("etc/editor")).unwrap();
        assert!(meta.file_type().is_symlink());
    }

    #[test]
    fn file_entry_replaces_lower_layer_symlink_without_following() {
        // The upper file must land at the symlink's own path — writing through
        // the link would clobber its target instead.
        let dest = scratch();
        let mut b = tar::Builder::new(Vec::new());
        append_file(&mut b, "data/real", b"keep");
        append_link(&mut b, tar::EntryType::Symlink, "data/alias", "real");
        apply_layer(
            &layer(manifest::IMAGE_LAYER_MEDIA_TYPE, b.into_inner().unwrap()),
            &dest,
        )
        .unwrap();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("data/alias", b"new")]),
            ),
            &dest,
        )
        .unwrap();
        assert!(!fs::symlink_metadata(dest.join("data/alias"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(dest.join("data/alias")).unwrap(), b"new");
        assert_eq!(fs::read(dest.join("data/real")).unwrap(), b"keep");
    }

    #[test]
    fn dir_entry_merges_with_lower_layer_dir() {
        // Overlay dirs merge: an upper layer's directory entry must NOT wipe the
        // lower layer's contents (only whiteouts delete).
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("opt/app/keep", b"k")]),
            ),
            &dest,
        )
        .unwrap();
        let mut b = tar::Builder::new(Vec::new());
        append_dir(&mut b, "opt/app/");
        append_file(&mut b, "opt/app/new", b"n");
        apply_layer(
            &layer(manifest::IMAGE_LAYER_MEDIA_TYPE, b.into_inner().unwrap()),
            &dest,
        )
        .unwrap();
        assert_eq!(fs::read(dest.join("opt/app/keep")).unwrap(), b"k");
        assert_eq!(fs::read(dest.join("opt/app/new")).unwrap(), b"n");
    }

    #[test]
    fn whiteout_deletes_a_lower_layer_file() {
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("var/keep", b"x")]),
            ),
            &dest,
        )
        .unwrap();
        // Upper layer whiteouts var/keep.
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("var/.wh.keep", b"")]),
            ),
            &dest,
        )
        .unwrap();
        assert!(
            !dest.join("var/keep").exists(),
            "whiteout must delete the file"
        );
    }

    #[test]
    fn opaque_whiteout_empties_directory() {
        let dest = scratch();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("opt/a", b"1"), ("opt/b", b"2")]),
            ),
            &dest,
        )
        .unwrap();
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                tar_with(&[("opt/.wh..wh..opq", b"")]),
            ),
            &dest,
        )
        .unwrap();
        assert!(!dest.join("opt/a").exists());
        assert!(!dest.join("opt/b").exists());
    }

    #[test]
    fn malicious_whiteout_cannot_delete_outside_rootfs() {
        // A layer whose whiteout climbs out of the rootfs must not touch the host.
        let base = scratch();
        let dest = base.join("rootfs");
        fs::create_dir_all(&dest).unwrap();
        let sentinel = base.join("SENTINEL"); // sibling of dest, i.e. dest/../SENTINEL
        fs::write(&sentinel, b"precious").unwrap();

        // Entry "../.wh.SENTINEL" → parent "..", would resolve to base/SENTINEL.
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                raw_tar(&[("../.wh.SENTINEL", b"")]),
            ),
            &dest,
        )
        .unwrap();
        assert!(
            sentinel.exists(),
            "whiteout escaped the rootfs and deleted a host file"
        );
    }

    #[test]
    fn malicious_opaque_whiteout_cannot_wipe_outside_rootfs() {
        let base = scratch();
        let dest = base.join("rootfs");
        fs::create_dir_all(&dest).unwrap();
        let sibling = base.join("other");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(sibling.join("keep"), b"x").unwrap();

        // "../other/.wh..wh..opq" → opaque on base/other would wipe its contents.
        apply_layer(
            &layer(
                manifest::IMAGE_LAYER_MEDIA_TYPE,
                raw_tar(&[("../other/.wh..wh..opq", b"")]),
            ),
            &dest,
        )
        .unwrap();
        assert!(
            sibling.join("keep").exists(),
            "opaque whiteout wiped a host dir"
        );
    }

    #[cfg(unix)]
    #[test]
    fn whiteout_cannot_escape_through_a_symlinked_component() {
        // A prior layer plants a symlink inside the rootfs pointing out; a later
        // whiteout must not delete through it. Lexical checks alone miss this.
        let base = scratch();
        let dest = base.join("rootfs");
        fs::create_dir_all(&dest).unwrap();
        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("target"), b"precious").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("evil")).unwrap();

        // File + opaque whiteouts that resolve through the symlink to `outside`.
        for entry in ["evil/.wh.target", "evil/.wh..wh..opq"] {
            apply_layer(
                &layer(manifest::IMAGE_LAYER_MEDIA_TYPE, raw_tar(&[(entry, b"")])),
                &dest,
            )
            .unwrap();
        }
        assert!(
            outside.join("target").exists(),
            "whiteout followed a symlink out of the rootfs"
        );
    }

    #[test]
    fn safe_join_rejects_escapes_allows_normal() {
        let base = Path::new("/root");
        assert_eq!(
            safe_join(base, Path::new("a/b")),
            Some(PathBuf::from("/root/a/b"))
        );
        assert_eq!(
            safe_join(base, Path::new("./a")),
            Some(PathBuf::from("/root/a"))
        );
        assert_eq!(safe_join(base, Path::new("../etc")), None);
        assert_eq!(safe_join(base, Path::new("a/../../etc")), None);
        assert_eq!(safe_join(base, Path::new("/etc")), None);
    }

    fn descriptor(size: i64) -> OciDescriptor {
        OciDescriptor {
            size,
            digest: "sha256:00".into(),
            media_type: manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE.into(),
            ..Default::default()
        }
    }

    #[test]
    fn total_layer_bytes_sums_and_clamps_negatives() {
        assert_eq!(total_layer_bytes(&[]), 0);
        assert_eq!(
            total_layer_bytes(&[descriptor(10), descriptor(20), descriptor(5)]),
            35
        );
        // A negative size (legal in the type, never valid) clamps to 0, so the bar
        // total can't underflow.
        assert_eq!(total_layer_bytes(&[descriptor(10), descriptor(-99)]), 10);
    }

    #[test]
    fn progress_templates_are_valid() {
        // A bad color/attribute token makes with_template Err, which would silently
        // drop all styling — so guard both templates parse.
        assert!(ProgressStyle::with_template(BAR_TEMPLATE).is_ok());
        assert!(ProgressStyle::with_template(SPINNER_TEMPLATE).is_ok());
    }

    #[test]
    fn progress_bar_tracks_total_or_spins() {
        assert_eq!(progress_bar(4096).length(), Some(4096));
        // A zero total has no known length — it's a bare spinner.
        assert_eq!(progress_bar(0).length(), None);
    }

    #[test]
    fn clear_on_failure_removes_partial_rootfs() {
        // A failed pull must leave nothing behind: a partial tree would be seen
        // as "present" and booted (never re-pulled) on the next run.
        let dest = scratch();
        fs::write(dest.join("partial-layer-file"), b"x").unwrap();
        let err = clear_on_failure::<()>(&dest, Err(anyhow::anyhow!("layer 2 truncated")));
        assert!(err.is_err());
        assert!(!dest.exists(), "partial rootfs must be cleared on failure");
    }

    #[test]
    fn clear_on_failure_keeps_rootfs_on_success() {
        let dest = scratch();
        fs::write(dest.join("etc-passwd"), b"x").unwrap();
        clear_on_failure(&dest, Ok(())).unwrap();
        assert!(
            dest.join("etc-passwd").exists(),
            "a successful pull must keep the unpacked rootfs"
        );
    }

    #[test]
    fn unsupported_media_type_errors() {
        let dest = scratch();
        let l = layer("application/vnd.oci.image.layer.v1.tar+zstd", vec![1, 2, 3]);
        let err = apply_layer(&l, &dest).unwrap_err();
        assert!(err.to_string().contains("unsupported"));
    }
}
