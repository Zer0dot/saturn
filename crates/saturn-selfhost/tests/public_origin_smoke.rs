use std::path::Path;
use std::process::Command;

#[test]
fn packaged_public_origin_smoke_preserves_loopback_and_authority_guards() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("python3")
        .arg(root.join("docker/tests/public_origin_smoke_test.py"))
        .output()
        .expect("Python 3 is required for the public origin smoke gate");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
