const WORKFLOW: &str = include_str!("../../../.github/workflows/ci.yml");

fn step(marker: &str) -> &str {
    WORKFLOW
        .split_once(marker)
        .expect("mandatory CI step")
        .1
        .split("\n      - ")
        .next()
        .expect("CI step body")
}

#[test]
fn mandatory_kernel_and_open_auth_diagnostics_survive_prior_probe_failure() {
    let kernel = step("- name: Prove packaged kernel boundary and integrated Rust tools");
    assert!(kernel.contains("(success() || failure())"));
    assert!(kernel.contains("steps.runtime_default_tests.outcome == 'success'"));
    assert!(kernel.contains("steps.isolation_prerequisite.outcome == 'success'"));
    assert!(!kernel.contains("continue-on-error"));
    for marker in [
        "- run: cargo clippy --all-targets --no-default-features -- -D warnings",
        r#"cargo test --no-default-features -- --skip "$cap""#,
    ] {
        let gate = step(marker);
        assert!(gate.contains("(success() || failure())"));
        assert!(gate.contains("steps.runtime_default_tests.outcome == 'success'"));
        assert!(!gate.contains("continue-on-error"));
    }
    let open_tests = step(r#"cargo test --no-default-features -- --skip "$cap""#);
    assert!(open_tests.contains("steps.runtime_open_clippy.outcome == 'success'"));
    assert!(open_tests.contains(
        r#"cargo test --no-default-features --test platform "$cap" -- --exact | tee "$RUNNER_TEMP/runtime-cap-no-default.log""#
    ));
    assert!(open_tests
        .contains(r#"grep -Fxq "test $cap ... ok" "$RUNNER_TEMP/runtime-cap-no-default.log""#));
    assert!(open_tests.contains(
        r#"grep -Eq '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in ' "$RUNNER_TEMP/runtime-cap-no-default.log""#
    ));
    let command = step("- name: Prove real user-namespace command boundary");
    assert!(command.contains("SATURN_REQUIRE_USERNS_TEST=1"));
    assert!(!command.contains("continue-on-error"));
}
