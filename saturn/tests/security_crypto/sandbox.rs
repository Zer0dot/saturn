use saturn::config::SandboxConfig;
use saturn::tools::sandbox::SandboxPolicy;
use std::path::Path;

#[test]
fn validate_path_confines_to_allowed_roots() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        enabled: true,
        allowed_roots: vec![dir.path().to_path_buf()],
    };

    assert!(policy.validate_path(Path::new("/etc/passwd")).is_err());
    assert!(policy.validate_path(Path::new("/tmp/escape.txt")).is_err());

    let inside = dir.path().join("test.txt");
    std::fs::write(&inside, "hello").unwrap();
    assert!(policy.validate_path(&inside).is_ok());
}

#[test]
fn from_config_with_explicit_paths() {
    let dir = tempfile::tempdir().unwrap();
    let config = SandboxConfig {
        enabled: true,
        allowed_paths: vec![dir.path().to_string_lossy().to_string()],
    };
    let policy = SandboxPolicy::from_config(&config).unwrap();
    assert_eq!(policy.allowed_roots.len(), 1);
    assert!(policy.enabled);
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_blocks_a_shell_write_outside_the_allowed_root() {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    // CWD tempdirs, not /tmp (always Landlock-allowlisted): one is the
    // sandbox root, the other the "outside" target that must be blocked.
    let sandbox_root = tempfile::tempdir_in(".").unwrap();
    let outside_dir = tempfile::tempdir_in(".").unwrap();
    let policy = SandboxPolicy {
        enabled: true,
        allowed_roots: vec![std::fs::canonicalize(sandbox_root.path()).unwrap()],
    };
    let touch = |path: &Path| {
        let policy = policy.clone();
        let mut command = Command::new("sh");
        command.arg("-c").arg(format!("touch {}", path.display()));
        // SAFETY: test-only; apply_landlock allocates after fork (not signal-safe).
        unsafe {
            command.pre_exec(move || {
                saturn::tools::sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
            });
        }
        command.output().unwrap();
    };

    let inside = sandbox_root.path().join("allowed");
    touch(&inside);
    assert!(inside.exists(), "the sandbox must still allow its own root");
    let escape = outside_dir.path().join("saturn-sandbox-test-escape");
    touch(&escape);
    assert!(
        !escape.exists(),
        "Sandbox escape: file was created outside allowed root"
    );
}
