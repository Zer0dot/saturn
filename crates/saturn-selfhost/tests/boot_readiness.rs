use std::path::Path;
use std::process::Command;

#[test]
fn post_network_readiness_diagnostics_and_disposable_gate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for script in [
        "docker/tests/boot_readiness_test.py",
        "selfhost/package/boot_readiness/test_gate.py",
    ] {
        let output = Command::new("python3")
            .arg(root.join(script))
            .output()
            .expect("Python 3 is required for the boot readiness gate");
        assert!(
            output.status.success(),
            "{script}:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
