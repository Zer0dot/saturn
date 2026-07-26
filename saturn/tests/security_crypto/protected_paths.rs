//! Integration coverage for file-tool path hardening: builtin `/proc /sys
//! /dev` deny fires even with empty operator `protected_paths`;
//! `protected_paths_resolved` auto-derives + merges DB/WAL/SHM sidecar paths
//! with operator entries; in-memory DB paths skip derivation; symlink
//! traversal is caught via canonicalize-before-match. Unit coverage of
//! `is_builtin_denied` lives in `src/tools/protected.rs`.

use saturn::config::Config;
use saturn::tools::protected::ProtectedPaths;
use std::path::{Path, PathBuf};

#[test]
fn default_config_blocks_proc_self_environ() {
    // Empty protected_paths must still block /proc/self/environ — otherwise
    // read_file could exfiltrate SATURN_CREDENTIALS__KEY.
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
    // Touch the DB file so canonicalize succeeds; sidecars (-wal/-shm)
    // intentionally don't exist — safe_canonicalize falls back to parent.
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
    assert!(protected.is_protected(&std::fs::canonicalize(&extra_file).unwrap()));
    assert!(protected.is_protected(&std::fs::canonicalize(&db_path).unwrap()));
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
        // No DB-derived entries; operator paths are empty too, so resolved is empty.
        assert!(
            resolved.is_empty(),
            "in-memory variant '{}' produced derived entries: {:?}",
            in_memory,
            resolved
        );
    }

    // Builtin deny still fires — an empty resolved list doesn't disable it.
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

/// Regression (selfhost incident): writing into a not-yet-existing nested dir
/// under the agent workspace was denied as "protected" because canonicalize
/// failed on the missing parent. The sibling state dir must stay denied.
#[test]
fn nested_new_dirs_in_workspace_allowed_while_state_dir_stays_denied() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(workspace.join("agents").join("a1")).unwrap();

    let mut cfg = Config::default();
    cfg.database.path = state.join("saturn.db").to_string_lossy().to_string();
    cfg.tools.protected_paths = vec![state.to_string_lossy().to_string()];
    let protected = ProtectedPaths::from_config(&cfg.protected_paths_resolved());

    let new_nested = workspace
        .join("agents")
        .join("a1")
        .join("windtunnel")
        .join("index.html");
    assert!(
        !protected.is_protected(&new_nested),
        "new nested path under workspace must not be protected: {:?}",
        new_nested
    );
    assert!(protected.is_protected(&state.join("saturn.db")));
    assert!(protected.is_protected(&state.join("nested").join("new.db")));
}

#[test]
#[cfg(unix)]
fn symlink_to_proc_caught_by_canonicalize() {
    // Symlink-to-/proc attack: canonicalize-before-match resolves the link,
    // so BUILTIN_DENY catches the resolved path.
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
