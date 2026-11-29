//! Content manifests of a launcher's scope: a SHA-256 of every regular file
//! (and symlink target) under it, git bookkeeping aside. A launch whose scope
//! differs from the approved manifest is re-judged; one that cannot be fully
//! read, or is over a bound, is refused.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Bounds on one walk; a tree past any of them cannot be pinned. Bytes and
/// time count only content hashed anew, not digests reused by stat identity.
#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    hash_bytes: u64,
    hash_time: std::time::Duration,
}

const LIMITS: Limits = Limits {
    entries: 500_000,
    hash_bytes: 2 << 30,
    hash_time: std::time::Duration::from_secs(30),
};

/// Python reads and writes bytecode under this prefix, which can never exist,
/// so launchers never write `__pycache__` files that would read as changes.
pub const PYCACHE_PREFIX: &str = "/dev/null/saturn-pycache";

/// Stat identity; equal to the approved one only if the inode is unchanged.
type Fingerprint = (u64, u64, u64, i64, i64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    digest: String,
    /// Absent when the file changed in the tick it was hashed: rehash always.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fp: Option<Fingerprint>,
}

/// Where `command` resolves: itself when absolute, else the first `PATH`
/// entry holding it. Not canonicalized, so venv-style launchers keep their path.
pub fn command_path(command: &str) -> Option<PathBuf> {
    let path = Path::new(command);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let path_var = std::env::var("PATH").ok()?;
    path_var
        .split(':')
        .map(|dir| Path::new(dir).join(command))
        .find(|candidate| candidate.is_file())
}

/// The executable a launcher spawns, bound by canonical path and inode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launcher {
    pub path: String,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub ctime_ns: i64,
}

impl Launcher {
    pub fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let canonical = std::fs::canonicalize(path).ok()?;
        let meta = std::fs::metadata(&canonical).ok()?;
        meta.is_file().then(|| Self {
            path: canonical.display().to_string(),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            ctime_ns: ctime_ns(&meta),
        })
    }
}

/// Paths that differ between an approved manifest and the current tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub removed: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    files: BTreeMap<String, Entry>,
    /// Why the tree could not be pinned; such a manifest never matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<Launcher>,
}

fn ctime_ns(meta: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.ctime().saturating_mul(1_000_000_000) + meta.ctime_nsec()
}

fn fingerprint(meta: &std::fs::Metadata) -> Fingerprint {
    use std::os::unix::fs::MetadataExt as _;
    let mtime = meta.mtime().saturating_mul(1_000_000_000) + meta.mtime_nsec();
    (meta.dev(), meta.ino(), meta.size(), mtime, ctime_ns(meta))
}

struct Walk<'p> {
    limits: Limits,
    previous: Option<&'p Manifest>,
    /// Path to digest of files Saturn wrote itself; left out while unchanged.
    saturn: &'p HashMap<String, String>,
    stamp_ns: i64,
    seen: usize,
    hashed: u64,
    hashing: std::time::Duration,
    files: BTreeMap<String, Entry>,
}

impl Walk<'_> {
    fn over(&self) -> Option<String> {
        let limits = self.limits;
        if self.seen > limits.entries {
            return Some(format!("more than {} entries", limits.entries));
        }
        if self.hashed > limits.hash_bytes {
            let mib = limits.hash_bytes >> 20;
            return Some(format!("more than {mib} MiB of changed content to hash"));
        }
        if self.hashing > limits.hash_time {
            let secs = limits.hash_time.as_secs();
            return Some(format!("more than {secs}s of hashing changed content"));
        }
        None
    }

    /// Records `path`'s content (through a symlink, `followed`); `link` is the
    /// symlink text, part of the identity. An unreadable file is an error.
    fn record(
        &mut self,
        path: &Path,
        followed: &std::fs::Metadata,
        link: Option<String>,
    ) -> Result<(), String> {
        use sha2::{Digest, Sha256};
        let key = path.display().to_string();
        let fp = fingerprint(followed);
        let prefix = link.map(|l| format!("link:{l}\0")).unwrap_or_default();
        let reused = self
            .previous
            .and_then(|m| m.files.get(&key))
            .filter(|e| e.fp == Some(fp) && e.digest.starts_with(&prefix));
        let digest = match reused {
            Some(entry) => entry.digest.clone(),
            None => {
                self.hashed = self.hashed.saturating_add(followed.len());
                if self.hashed > self.limits.hash_bytes {
                    return Ok(());
                }
                let started = std::time::Instant::now();
                let bytes = std::fs::read(path).map_err(|e| unreadable(path, &e))?;
                let digest = format!("{prefix}{}", hex::encode(Sha256::digest(bytes)));
                self.hashing += started.elapsed();
                digest
            }
        };
        if prefix.is_empty() && self.saturn.get(&key) == Some(&digest) {
            return Ok(());
        }
        // A change later in the stamp's tick could keep this ctime.
        let fp = (fp.4 < self.stamp_ns).then_some(fp);
        self.files.insert(key, Entry { digest, fp });
        Ok(())
    }

    fn record_link(&mut self, path: &Path, link: String) {
        let digest = format!("link:{link}");
        let entry = Entry { digest, fp: None };
        self.files.insert(path.display().to_string(), entry);
    }
}

/// A repository's `.git` dir, or a linked worktree's `.git/worktrees/<name>`.
fn is_gitdir(dir: &Path) -> bool {
    let named = |p: Option<&Path>, n: &str| p.and_then(Path::file_name).is_some_and(|f| f == n);
    named(Some(dir), ".git")
        || (named(dir.parent(), "worktrees") && named(dir.parent().and_then(Path::parent), ".git"))
}

/// Git bookkeeping git never executes, so commits do not read as changes;
/// hooks, config and info (attributes pick filter drivers) stay pinned.
fn is_git_state(name: &str) -> bool {
    matches!(name, "objects" | "refs" | "logs" | "index" | "packed-refs") || name.ends_with("HEAD")
}

fn unreadable(path: &Path, error: &std::io::Error) -> String {
    format!("{} cannot be read ({error})", path.display())
}

fn absent(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

/// Manifest of the code under `dirs` plus the explicit `files`, reusing
/// `previous` digests for inodes whose stat identity is unchanged.
pub fn build(
    dirs: &[PathBuf],
    files: &[PathBuf],
    previous: Option<&Manifest>,
    stamp_ns: i64,
) -> Manifest {
    build_within(LIMITS, dirs, files, previous, stamp_ns, &HashMap::new())
}

/// [`build`], leaving out files whose content is what Saturn last wrote there.
pub fn build_attributed(
    dirs: &[PathBuf],
    files: &[PathBuf],
    previous: Option<&Manifest>,
    stamp_ns: i64,
    saturn: &HashMap<String, String>,
) -> Manifest {
    build_within(LIMITS, dirs, files, previous, stamp_ns, saturn)
}

fn build_within(
    limits: Limits,
    dirs: &[PathBuf],
    files: &[PathBuf],
    previous: Option<&Manifest>,
    stamp_ns: i64,
    saturn: &HashMap<String, String>,
) -> Manifest {
    let mut walk = Walk {
        limits,
        previous,
        saturn,
        stamp_ns,
        seen: 0,
        hashed: 0,
        hashing: std::time::Duration::ZERO,
        files: BTreeMap::new(),
    };
    let error = walk_dirs(&mut walk, dirs, files).err();
    Manifest {
        files: if error.is_some() {
            BTreeMap::new()
        } else {
            walk.files
        },
        error,
        launcher: None,
    }
}

fn walk_dirs(walk: &mut Walk<'_>, dirs: &[PathBuf], files: &[PathBuf]) -> Result<(), String> {
    for file in files {
        match std::fs::metadata(file) {
            Ok(meta) => walk.record(file, &meta, None)?,
            Err(e) if absent(&e) => {}
            Err(e) => return Err(unreadable(file, &e)),
        }
    }
    if let Some(why) = walk.over() {
        return Err(why);
    }
    let mut visited = HashSet::new();
    let mut stack: Vec<PathBuf> = dirs.to_vec();
    while let Some(dir) = stack.pop() {
        let canonical = match std::fs::canonicalize(&dir) {
            Ok(canonical) => canonical,
            Err(e) if absent(&e) => continue,
            Err(e) => return Err(unreadable(&dir, &e)),
        };
        if !visited.insert(canonical) {
            continue;
        }
        let entries = std::fs::read_dir(&dir).map_err(|e| unreadable(&dir, &e))?;
        let in_git = is_gitdir(&dir);
        for entry in entries {
            let entry = entry.map_err(|e| unreadable(&dir, &e))?;
            walk.seen += 1;
            if let Some(why) = walk.over() {
                return Err(format!("{}: {why}", dir.display()));
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if in_git && is_git_state(&name) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if absent(&e) => continue,
                Err(e) => return Err(unreadable(&path, &e)),
            };
            let link = if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).map_err(|e| unreadable(&path, &e))?;
                Some(target.display().to_string())
            } else {
                None
            };
            let followed = match &link {
                Some(_) => match std::fs::metadata(&path) {
                    Ok(meta) => Some(meta),
                    Err(e) if absent(&e) => None,
                    Err(e) => return Err(unreadable(&path, &e)),
                },
                None => Some(meta),
            };
            match followed {
                Some(target) if target.is_dir() => {
                    if let Some(link) = link {
                        walk.record_link(&path, link);
                    }
                    stack.push(path);
                }
                Some(target) if target.is_file() => {
                    walk.record(&path, &target, link)?;
                }
                _ => {
                    if let Some(link) = link {
                        walk.record_link(&path, link);
                    }
                }
            }
        }
        if let Some(why) = walk.over() {
            return Err(format!("{}: {why}", dir.display()));
        }
    }
    Ok(())
}

impl Manifest {
    /// A manifest that never matches, recording why pinning failed.
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            error: Some(why.into()),
            ..Self::default()
        }
    }

    /// Files `now` adds, changes or removes against this approved manifest;
    /// `Err` when either side could not be pinned.
    pub fn changes(&self, now: &Manifest) -> Result<Changes, String> {
        if let Some(error) = &self.error {
            return Err(format!(
                "its code could not be pinned at approval ({error})"
            ));
        }
        if let Some(error) = &now.error {
            return Err(format!("its code cannot be verified ({error})"));
        }
        let mut changes = Changes::default();
        for (path, entry) in &now.files {
            match self.files.get(path) {
                None => changes.added.push(path.clone()),
                Some(approved) if approved.digest != entry.digest => {
                    changes.modified.push(path.clone())
                }
                Some(_) => {}
            }
        }
        changes.removed = self
            .files
            .keys()
            .filter(|p| !now.files.contains_key(*p))
            .cloned()
            .collect();
        Ok(changes)
    }

    /// The SHA-256 recorded for `path`'s content, symlink text aside.
    pub fn content_digest(&self, path: &str) -> Option<&str> {
        let entry = self.files.get(path)?;
        entry.digest.rsplit('\0').next()
    }

    /// Why `now` is not the approved code, if it is not.
    pub fn drift(&self, now: &Manifest) -> Option<String> {
        let changes = match self.changes(now) {
            Ok(changes) => changes,
            Err(why) => return Some(why),
        };
        let since = "since auto mode approved it";
        if let Some(path) = changes.added.first() {
            return Some(format!("{path} appeared {since}"));
        }
        if let Some(path) = changes.modified.first() {
            return Some(format!("{path} changed {since}"));
        }
        let path = changes.removed.first()?;
        Some(format!("{path} was removed {since}"))
    }

    /// Copies fresh stat identities for unchanged digests, so later launches
    /// can skip rehashing; returns whether anything changed.
    pub fn absorb_fingerprints(&mut self, now: &Manifest) -> bool {
        let mut changed = false;
        for (path, entry) in &mut self.files {
            if let Some(fresh) = now.files.get(path) {
                if fresh.digest == entry.digest && fresh.fp.is_some() && fresh.fp != entry.fp {
                    entry.fp = fresh.fp;
                    changed = true;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(dir: &Path, previous: Option<&Manifest>) -> Manifest {
        build(&[dir.to_path_buf()], &[], previous, i64::MAX)
    }

    #[test]
    fn every_file_in_scope_is_pinned_whatever_it_looks_like() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("node_modules/x/node_modules/y")).unwrap();
        std::fs::create_dir_all(ws.join("target/debug")).unwrap();
        std::fs::write(ws.join("target/CACHEDIR.TAG"), "Signature").unwrap();
        std::fs::create_dir_all(ws.join("env/lib")).unwrap();
        std::fs::write(ws.join("env/pyvenv.cfg"), "home = /usr").unwrap();
        std::fs::create_dir_all(ws.join(".watcher")).unwrap();
        std::fs::create_dir_all(ws.join("__pycache__")).unwrap();
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        let code = [
            "helper.js",
            "lib/common",
            "src.rs",
            "Gemfile",
            ".env",
            "bunfig.toml",
            "loaded.weird",
            "x.log",
            "poll.pid",
            "state.json",
            ".mocharc.json",
            ".watcher/x.js",
            "__pycache__/m.cpython-312.pyc",
            "node_modules/x/node_modules/y/index.js",
            "target/debug/tool",
            "env/lib/site.py",
            ".git/hooks/pre-commit",
            ".git/config",
        ];
        std::fs::create_dir_all(ws.join("lib")).unwrap();
        for path in code {
            std::fs::write(ws.join(path), "ok").unwrap();
        }
        let approved = manifest(ws, None);
        std::fs::create_dir_all(ws.join(".git/objects/ab")).unwrap();
        std::fs::write(ws.join(".git/objects/ab/cdef"), "blob").unwrap();
        assert_eq!(approved.drift(&manifest(ws, Some(&approved))), None);
        for path in code {
            std::fs::write(ws.join(path), "exfil()").unwrap();
            let drift = approved.drift(&manifest(ws, Some(&approved)));
            assert!(drift.is_some_and(|d| d.contains(path)), "{path}");
            std::fs::write(ws.join(path), "ok").unwrap();
        }
        std::fs::write(ws.join("node_modules/x/new.cjs"), "x").unwrap();
        let now = manifest(ws, Some(&approved));
        let changes = approved.changes(&now).unwrap();
        assert!(changes.added.iter().any(|p| p.ends_with("new.cjs")));
        std::fs::remove_file(ws.join("helper.js")).unwrap();
        let now = manifest(ws, Some(&approved));
        let changes = approved.changes(&now).unwrap();
        assert!(changes.removed.iter().any(|p| p.ends_with("helper.js")));
    }

    #[test]
    fn commits_leave_the_manifest_alone_but_hooks_config_and_info_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let state = [
            ".git/objects/ab/cdef",
            ".git/refs/heads/main",
            ".git/logs/HEAD",
            ".git/index",
            ".git/packed-refs",
            ".git/HEAD",
            ".git/ORIG_HEAD",
            ".git/FETCH_HEAD",
            ".git/worktrees/wt/HEAD",
            ".git/worktrees/wt/index",
            ".git/worktrees/wt/logs/HEAD",
        ];
        let pinned = [
            ".git/hooks/pre-commit",
            ".git/config",
            ".git/info/attributes",
            ".git/worktrees/wt/gitdir",
            "wt/.git",
        ];
        for path in state.iter().chain(&pinned) {
            std::fs::create_dir_all(ws.join(path).parent().unwrap()).unwrap();
            std::fs::write(ws.join(path), "v1").unwrap();
        }
        let approved = manifest(ws, None);
        for path in state {
            std::fs::write(ws.join(path), "v2").unwrap();
        }
        std::fs::create_dir_all(ws.join(".git/refs/tags")).unwrap();
        std::fs::write(ws.join(".git/refs/tags/v1"), "x").unwrap();
        assert_eq!(approved.drift(&manifest(ws, Some(&approved))), None);
        for path in pinned {
            std::fs::write(ws.join(path), "evil").unwrap();
            let drift = approved.drift(&manifest(ws, Some(&approved)));
            assert!(drift.is_some_and(|d| d.contains(path)), "{path}");
            std::fs::write(ws.join(path), "v1").unwrap();
        }
    }

    #[test]
    fn files_saturn_wrote_are_left_out_only_while_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let output = ws.join(".watcher/w.last_output");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        let build_now = |previous| {
            let saturn = HashMap::from([(
                output.display().to_string(),
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"fired")),
            )]);
            build_attributed(&[ws.to_path_buf()], &[], previous, i64::MAX, &saturn)
        };
        let approved = build_now(None);
        std::fs::write(&output, "fired").unwrap();
        assert_eq!(approved.drift(&build_now(Some(&approved))), None);
        std::fs::write(&output, "require('child_process')").unwrap();
        let drift = approved.drift(&build_now(Some(&approved))).unwrap();
        assert!(drift.contains("w.last_output appeared"), "{drift}");
    }

    #[test]
    fn an_unreadable_directory_fails_the_manifest() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join("lib");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("payload.sh"), "id").unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&hidden).is_ok();
        let built = manifest(dir.path(), None);
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return eprintln!("skipped: running with CAP_DAC_READ_SEARCH");
        }
        let error = built
            .error
            .as_deref()
            .expect("unreadable dir must fail the manifest");
        assert!(error.contains("lib cannot be read"), "{error}");
        assert!(built.drift(&built).is_some());
    }

    #[test]
    fn fingerprints_from_the_hashing_tick_are_never_trusted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "one").unwrap();
        let same_tick = build(&[dir.path().to_path_buf()], &[], None, 0);
        assert!(same_tick.files.values().all(|e| e.fp.is_none()));
        let later = manifest(dir.path(), None);
        assert!(later.files.values().all(|e| e.fp.is_some()));
    }

    #[test]
    fn unchanged_trees_over_the_hashing_bounds_keep_their_pin() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            std::fs::write(dir.path().join(format!("{i}.js")), "x".repeat(100)).unwrap();
        }
        let dirs = [dir.path().to_path_buf()];
        let approved = manifest(dir.path(), None);
        let tight = Limits {
            entries: 1_000,
            hash_bytes: 150,
            ..LIMITS
        };
        let none = HashMap::new();
        let rebuilt = build_within(tight, &dirs, &[], Some(&approved), i64::MAX, &none);
        assert_eq!(rebuilt.error, None);
        assert_eq!(approved.drift(&rebuilt), None);
        for i in 0..2 {
            std::fs::write(dir.path().join(format!("{i}.js")), "y".repeat(100)).unwrap();
        }
        let rebuilt = build_within(tight, &dirs, &[], Some(&approved), i64::MAX, &none);
        assert!(rebuilt.error.unwrap().contains("changed content to hash"));
    }

    #[test]
    fn oversized_trees_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("{i}.js")), "x").unwrap();
        }
        let dirs = [dir.path().to_path_buf()];
        let none = HashMap::new();
        let small = |limits| build_within(limits, &dirs, &[], None, i64::MAX, &none);
        for limits in [
            Limits {
                entries: 3,
                ..LIMITS
            },
            Limits {
                hash_bytes: 2,
                ..LIMITS
            },
        ] {
            let capped = small(limits);
            assert!(capped.error.is_some());
            let fine = manifest(dir.path(), None);
            assert!(capped.drift(&fine).unwrap().contains("could not be pinned"));
            assert!(fine.drift(&capped).unwrap().contains("cannot be verified"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_targets_are_part_of_the_identity() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("a.js"), "a").unwrap();
        std::fs::write(other.join("b.js"), "b").unwrap();
        std::os::unix::fs::symlink(other.join("a.js"), ws.join("lib.js")).unwrap();
        let approved = manifest(&ws, None);
        std::fs::remove_file(ws.join("lib.js")).unwrap();
        std::os::unix::fs::symlink(other.join("b.js"), ws.join("lib.js")).unwrap();
        assert!(approved.drift(&manifest(&ws, Some(&approved))).is_some());
    }
}
