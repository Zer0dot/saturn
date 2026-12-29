use std::process::Command;

fn run_fixture(program: &[&str], mode: &str) {
    let output = Command::new(program[0])
        .args(&program[1..])
        .args([
            "-I",
            "-c",
            include_str!("reject_gateway_port_fixture.py"),
            mode,
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/reject_gateway_port.py"),
        ])
        .output()
        .expect("run gateway rule fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn guest_rule_rejects_only_tcp_to_the_gateway_port_and_reports_a_refusal() {
    run_fixture(&["python3"], "encoding");
}

#[cfg(target_os = "linux")]
#[test]
fn kernel_enforces_the_gateway_rule() {
    // Hosted runners block unprivileged user namespaces but have sudo.
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        return run_fixture(&["sudo", "-n", "unshare", "-n", "python3"], "kernel");
    }
    let usable = Command::new("unshare").args(["-rn", "true"]).output();
    if !usable.is_ok_and(|out| out.status.success()) {
        eprintln!("no unprivileged network namespace; skipping kernel check");
        return;
    }
    run_fixture(&["unshare", "-rn", "python3"], "kernel");
}
