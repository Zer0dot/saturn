use std::path::Path;
use std::process::Command;

#[test]
fn native_scripts_require_the_managed_vm_launcher() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .arg(root.join("docker/tests/launcher_test.py"))
        .output()
        .expect("Python 3 is required for the launcher gate");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
