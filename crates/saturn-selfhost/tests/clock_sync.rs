use std::process::Command;

#[test]
fn guest_clock_sync_uses_live_backend_samples_and_survives_errors() {
    let output = Command::new("python3")
        .args([
            "-I",
            "-c",
            include_str!("clock_sync_fixture.py"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/clock_sync.py"),
        ])
        .output()
        .expect("run guest clock fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
