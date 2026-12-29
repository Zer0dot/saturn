//! Runs the agent-namespace and RTK adapter scripts' own unit tests, so CI
//! covers them too.

use std::path::PathBuf;
use std::process::{Command, Output};

fn run_script(path: &str) -> Option<Output> {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("saturn/ always has a parent")
        .join(path);
    assert!(script.is_file(), "missing {}", script.display());
    Command::new("python3").arg(&script).output().ok()
}

#[track_caller]
fn assert_passed(out: Output, what: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{what} unit tests failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        stderr,
    );
    // Without verbosity a script prints only its `OK (skipped=N)` total.
    for skipped in stderr.lines().filter(|line| line.contains("skipped")) {
        eprintln!("{what}: {skipped}");
    }
}

/// The test imports `agent-ns.py`, so a syntax error in it fails here too.
#[test]
fn agent_ns_script_unit_tests_pass() {
    let Some(out) = run_script("docker/tests/agent_ns_test.py") else {
        // CI always has python3; a local skip must not read as coverage.
        assert!(std::env::var_os("CI").is_none(), "python3 missing in CI");
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    assert_passed(out, "agent-ns.py");
}

#[test]
fn rtk_adapter_unit_tests_pass() {
    let out =
        run_script("docker/tests/rtk_filter_test.py").expect("RTK adapter tests require python3");
    assert_passed(out, "RTK adapter");
}
