//! Integration coverage for file-tool path hardening: builtin `/proc /sys
//! /dev` deny fires even with empty operator `protected_paths`;
//! `protected_paths_resolved` auto-derives + merges DB/WAL/SHM sidecar paths
//! with operator entries; in-memory DB paths skip derivation; symlink
//! traversal is caught via canonicalize-before-match. Unit coverage of
//! `is_builtin_denied` lives in `src/tools/protected.rs`.

use saturn::config::Config;
use saturn::tools::protected::ProtectedPaths;
use std::path::{Path, PathBuf};

/// The default config with its database at `db` and `extra` operator paths.
fn config(db: &Path, extra: &[&Path]) -> Config {
    let mut cfg = Config::default();
    cfg.database.path = db.to_string_lossy().to_string();
    cfg.tools.protected_paths = extra
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    cfg
}

fn protected(cfg: &Config) -> ProtectedPaths {
    ProtectedPaths::from_config(&cfg.protected_paths_resolved())
}

#[test]
fn default_config_denies_builtins_and_allows_typical_workspace_paths() {
    // Empty protected_paths must still block /proc/self/environ — otherwise
    // read_file could exfiltrate SATURN_CREDENTIALS__KEY.
    let protected = protected(&Config::default());
    for denied in [
        "/proc/self/environ",
        "/proc/1/environ",
        "/sys/kernel/hostname",
        "/dev/null",
        "/dev/urandom",
    ] {
        assert!(protected.is_protected(Path::new(denied)), "{denied}");
    }
    // /tmp exists and is not in BUILTIN_DENY — must canonicalize and pass.
    for allowed in ["/tmp", "/etc"] {
        assert!(!protected.is_protected(Path::new(allowed)), "{allowed}");
    }
}

#[test]
fn database_path_and_sidecars_auto_protected() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("canvas.db");
    // Touch the DB file so canonicalize succeeds; sidecars (-wal/-shm)
    // intentionally don't exist — safe_canonicalize falls back to parent.
    std::fs::write(&db_path, b"").unwrap();

    let cfg = config(&db_path, &[]);
    let resolved = cfg.protected_paths_resolved();
    let db = db_path.to_string_lossy();
    for derived in [
        db.to_string(),
        format!("{db}-wal"),
        format!("{db}-shm"),
        format!("{db}-journal"),
    ] {
        assert!(
            resolved.contains(&derived),
            "{derived} missing: {resolved:?}"
        );
    }

    let protected = protected(&cfg);
    let canonical = std::fs::canonicalize(&db_path).unwrap();
    let canonical = canonical.to_string_lossy();
    for path in [
        canonical.to_string(),
        format!("{canonical}-wal"),
        format!("{canonical}-shm"),
    ] {
        assert!(protected.is_protected(&PathBuf::from(&path)), "{path}");
    }
}

#[test]
fn operator_paths_merge_with_derived_db_paths() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("canvas.db");
    std::fs::write(&db_path, b"").unwrap();

    let extra_dir = tempfile::tempdir().unwrap();
    let extra_file = extra_dir.path().join("secret.txt");
    std::fs::write(&extra_file, b"hush").unwrap();

    let protected = protected(&config(&db_path, &[&extra_file]));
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
        let resolved = config(Path::new(in_memory), &[]).protected_paths_resolved();
        // No DB-derived entries; operator paths are empty too, so resolved is empty.
        assert!(
            resolved.is_empty(),
            "in-memory variant '{in_memory}' produced derived entries: {resolved:?}"
        );
    }

    // Builtin deny still fires — an empty resolved list doesn't disable it.
    let protected = protected(&config(Path::new(":memory:"), &[]));
    assert!(protected.is_protected(Path::new("/proc/self/environ")));
}

/// A real DB at `/tmp/canvas:memory:foo.db` must not skip auto-protection.
#[test]
fn in_memory_predicate_does_not_false_match_pathological_paths() {
    let cfg = config(Path::new("/tmp/canvas:memory:foo.db"), &[]);
    let resolved = cfg.protected_paths_resolved();
    assert!(
        resolved.iter().any(|p| p == &cfg.database.path),
        "real on-disk path containing ':memory:' substring was incorrectly \
         treated as in-memory: {:?}",
        resolved
    );
}

/// A missing parent must not make a new nested workspace path look protected,
/// while the sibling state dir stays denied.
#[test]
fn nested_new_dirs_in_workspace_allowed_while_state_dir_stays_denied() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(workspace.join("agents").join("a1")).unwrap();

    let protected = protected(&config(&state.join("saturn.db"), &[&state]));
    let new_nested = workspace.join("agents/a1/windtunnel/index.html");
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
    // canonicalize-before-match resolves the link, so BUILTIN_DENY catches it.
    let dir = tempfile::tempdir().unwrap();
    let escape = dir.path().join("escape");
    std::os::unix::fs::symlink("/proc", &escape).unwrap();

    let traversed = escape.join("self").join("environ");
    assert!(
        protected(&Config::default()).is_protected(&traversed),
        "symlink traversal to {:?} should be caught",
        traversed
    );
}
