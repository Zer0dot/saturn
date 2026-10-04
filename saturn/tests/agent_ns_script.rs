//! Runs the agent-namespace script's own unit tests, so CI covers it too.

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("saturn/ always has a parent")
        .to_path_buf()
}

#[test]
fn agent_ns_script_unit_tests_pass() {
    let tests = repo_root().join("docker/tests/agent_ns_test.py");
    assert!(tests.is_file(), "missing {}", tests.display());

    let Ok(out) = Command::new("python3").arg(&tests).output() else {
        // CI always has python3; a local skip must not read as coverage.
        assert!(std::env::var_os("CI").is_none(), "python3 missing in CI");
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    assert!(
        out.status.success(),
        "agent-ns.py unit tests failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn agent_ns_script_compiles() {
    let script = repo_root().join("docker/agent-ns.py");
    let Ok(out) = Command::new("python3")
        .arg("-m")
        .arg("py_compile")
        .arg(&script)
        .output()
    else {
        // CI always has python3; a local skip must not read as coverage.
        assert!(std::env::var_os("CI").is_none(), "python3 missing in CI");
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    assert!(
        out.status.success(),
        "agent-ns.py does not compile:\n{}",
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn rtk_adapter_unit_tests_pass() {
    let out = Command::new("python3")
        .arg(repo_root().join("docker/tests/rtk_filter_test.py"))
        .output()
        .expect("RTK adapter tests require python3");
    assert!(
        out.status.success(),
        "RTK adapter tests failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
