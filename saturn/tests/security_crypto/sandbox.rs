use saturn::config::SandboxConfig;
use saturn::tools::sandbox::SandboxPolicy;
use std::path::Path;

#[test]
fn file_tool_rejects_outside_path() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        enabled: true,
        allowed_roots: vec![dir.path().to_path_buf()],
    };

    // Path outside the allowed root should be rejected
    assert!(policy.validate_path(Path::new("/etc/passwd")).is_err());
    assert!(policy.validate_path(Path::new("/tmp/escape.txt")).is_err());

    // Path inside the allowed root should be accepted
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
mod linux {
    use super::*;
    use std::process::Command;

    #[test]
    fn bash_sandbox_blocks_outside_write() {
        // Create tempdirs in CWD (not /tmp) since /tmp is always in the
        // Landlock write allowlist. One is the sandbox root, the other is
        // the "outside" target that should be blocked.
        let sandbox_root = tempfile::tempdir_in(".").unwrap();
        let outside_dir = tempfile::tempdir_in(".").unwrap();
        let escape_path = outside_dir.path().join("saturn-sandbox-test-escape");

        let policy = SandboxPolicy {
            enabled: true,
            allowed_roots: vec![std::fs::canonicalize(sandbox_root.path()).unwrap()],
        };

        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("touch {}", escape_path.display()))
            .pre_exec_landlock(&policy)
            .output();

        match output {
            Ok(out) => {
                // touch should have failed with a non-zero exit code
                assert!(
                    !out.status.success() || !escape_path.exists(),
                    "Sandbox escape: file was created outside allowed root"
                );
            }
            Err(_) => {
                // spawn itself may fail, which is also acceptable
            }
        }
    }

    trait PreExecLandlock {
        fn pre_exec_landlock(&mut self, policy: &SandboxPolicy) -> &mut Self;
    }

    impl PreExecLandlock for Command {
        fn pre_exec_landlock(&mut self, policy: &SandboxPolicy) -> &mut Self {
            use std::os::unix::process::CommandExt;
            let policy = policy.clone();
            unsafe {
                self.pre_exec(move || {
                    saturn::tools::sandbox::apply_landlock(&policy).map_err(std::io::Error::other)
                });
            }
            self
        }
    }
}
