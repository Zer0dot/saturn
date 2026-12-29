use std::path::Path;
use std::process::Command;

#[test]
fn shipped_proxy_configs_disable_control_without_breaking_routes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .arg(root.join("docker/tests/caddy_boundary_test.py"))
        .output()
        .expect("Python 3 is required for the proxy gate");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        stderr
    );
    for skipped in stderr.lines().filter(|line| line.contains(" skipped ")) {
        eprintln!("{skipped}");
    }
}
