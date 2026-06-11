//! Integration coverage for `Bundle B` (file-tool path hardening):
//!
//! - Builtin deny of `/proc /sys /dev` runs even when operator
//!   `protected_paths` is empty (Crit #2).
//! - `Config::protected_paths_resolved` auto-derives the SQLite DB + WAL/SHM
//!   sidecars from `database.path` (Crit #3).
//! - Operator entries merge with derived entries.
//! - In-memory DB paths skip derivation.
//! - Symlink traversal is caught via canonicalize-before-match.
//!
//! Unit coverage of `is_builtin_denied` itself lives in `src/tools/protected.rs`
//! under `#[cfg(test)] mod tests`.

use saturn::config::Config;
use saturn::tools::protected::ProtectedPaths;
use std::path::{Path, PathBuf};

#[test]
fn default_config_blocks_proc_self_environ() {
    // The load-bearing invariant for Crit #2: default-dev install
    // (`protected_paths = []`) must still refuse /proc/self/environ. This
    // is what stops a single read_file call from exfiltrating
    // SATURN_CREDENTIALS__KEY.
    let cfg = Config::default();
    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());
    assert!(protected.is_protected(Path::new("/proc/self/environ")));
    assert!(protected.is_protected(Path::new("/proc/1/environ")));
    assert!(protected.is_protected(Path::new("/sys/kernel/hostname")));
    assert!(protected.is_protected(Path::new("/dev/null")));
    assert!(protected.is_protected(Path::new("/dev/urandom")));
}

#[test]
fn default_config_allows_typical_workspace_paths() {
    let cfg = Config::default();
    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());
    // /tmp exists and is not in BUILTIN_DENY — must canonicalize and pass.
    assert!(!protected.is_protected(Path::new("/tmp")));
    assert!(!protected.is_protected(Path::new("/etc")));
}

#[test]
fn database_path_and_sidecars_auto_protected() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("canvas.db");
    // Touch the DB file so canonicalize succeeds for the main entry.
    // Sidecars (-wal, -shm) intentionally don't exist — safe_canonicalize
    // falls back to parent-canonicalize for them.
    std::fs::write(&db_path, b"").unwrap();

    let mut cfg = Config::default();
    cfg.database.path = db_path.to_string_lossy().to_string();

    let resolved = cfg.protected_paths_resolved();
    assert!(
        resolved.iter().any(|p| p == &db_path.to_string_lossy()),
        "DB path missing from resolved list: {:?}",
        resolved
    );
    let wal = format!("{}-wal", db_path.to_string_lossy());
    let shm = format!("{}-shm", db_path.to_string_lossy());
    let journal = format!("{}-journal", db_path.to_string_lossy());
    assert!(resolved.contains(&wal), "WAL missing: {:?}", resolved);
    assert!(resolved.contains(&shm), "SHM missing: {:?}", resolved);
    assert!(
        resolved.contains(&journal),
        "rollback-journal missing: {:?}",
        resolved
    );

    // And the ProtectedPaths actually catches accesses to all three.
    let protected = ProtectedPaths::from_config(&resolved);
    let canonical_db = std::fs::canonicalize(&db_path).unwrap();
    assert!(protected.is_protected(&canonical_db));
    assert!(protected.is_protected(&PathBuf::from(format!(
        "{}-wal",
        canonical_db.to_string_lossy()
    ))));
    assert!(protected.is_protected(&PathBuf::from(format!(
        "{}-shm",
        canonical_db.to_string_lossy()
    ))));
}

#[test]
fn operator_paths_merge_with_derived_db_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("canvas.db");
    std::fs::write(&db_path, b"").unwrap();

    let extra_dir = tempfile::tempdir().unwrap();
    let extra_file = extra_dir.path().join("secret.txt");
    std::fs::write(&extra_file, b"hush").unwrap();

    let mut cfg = Config::default();
    cfg.database.path = db_path.to_string_lossy().to_string();
    cfg.tools.protected_paths = vec![extra_file.to_string_lossy().to_string()];

    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());
    // Both the operator entry AND the derived DB path are protected.
    assert!(protected.is_protected(&std::fs::canonicalize(&extra_file).unwrap()));
    assert!(protected.is_protected(&std::fs::canonicalize(&db_path).unwrap()));
    // And builtin denies still fire on top:
    assert!(protected.is_protected(Path::new("/proc/self/environ")));
}

#[test]
fn in_memory_database_skips_derivation() {
    for in_memory in [
        ":memory:",
        ":memory:?cache=shared",
        "file::memory:?cache=shared",
        "file:named_db?mode=memory&cache=shared",
    ] {
        let mut cfg = Config::default();
        cfg.database.path = in_memory.to_string();
        let resolved = cfg.protected_paths_resolved();
        // No DB-derived entries in the resolved list (operator paths are
        // empty in default config, so resolved should also be empty).
        assert!(
            resolved.is_empty(),
            "in-memory variant '{}' produced derived entries: {:?}",
            in_memory,
            resolved
        );
    }

    // Builtin deny still fires regardless — the empty-resolved list
    // doesn't disable BUILTIN_DENY.
    let mut cfg = Config::default();
    cfg.database.path = ":memory:".to_string();
    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());
    assert!(protected.is_protected(Path::new("/proc/self/environ")));
}

/// Defensive: pathological on-disk paths whose filename happens to *contain*
/// the `:memory:` token must NOT trip the in-memory short-circuit, otherwise
/// a real DB at `/tmp/canvas:memory:foo.db` would skip auto-protection.
#[test]
fn in_memory_predicate_does_not_false_match_pathological_paths() {
    let mut cfg = Config::default();
    cfg.database.path = "/tmp/canvas:memory:foo.db".to_string();
    let resolved = cfg.protected_paths_resolved();
    assert!(
        resolved.iter().any(|p| p == &cfg.database.path),
        "real on-disk path containing ':memory:' substring was incorrectly \
         treated as in-memory: {:?}",
        resolved
    );
}

#[test]
#[cfg(unix)]
fn symlink_to_proc_caught_by_canonicalize() {
    // The "agent puts a symlink to /proc inside its workspace then reads
    // through it" attack. Canonicalize-before-match resolves the symlink,
    // and the BUILTIN_DENY check catches the resolved /proc path.
    let dir = tempfile::tempdir().unwrap();
    let escape = dir.path().join("escape");
    std::os::unix::fs::symlink("/proc", &escape).unwrap();

    let cfg = Config::default();
    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());
    let traversed = escape.join("self").join("environ");
    assert!(
        protected.is_protected(&traversed),
        "symlink traversal to {:?} should be caught",
        traversed
    );
}
