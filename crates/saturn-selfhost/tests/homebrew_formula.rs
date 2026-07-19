//! Pins the checked-in Homebrew formula to the mac tarball layout and to the
//! sentinel lines the release workflow's tap-bump sed rewrites.

use std::fs;
use std::path::Path;

fn formula() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../selfhost/package/homebrew/Formula/saturn.rb");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn exec_script_targets_the_tarball_binary_path() {
    // build-macdir.sh packages the binary at bin/saturn under the tarball's
    // single top dir; after `libexec.install Dir["*"]` it is libexec/bin/saturn.
    assert!(
        formula().contains(r#"bin.write_exec_script libexec/"bin/saturn""#),
        "formula must exec-script libexec/\"bin/saturn\" (tarball has no top-level saturn)"
    );
}

#[test]
fn install_never_relocates_the_entitled_binary() {
    // A symlinked/relocated Mach-O gets re-signed by Homebrew and loses the
    // com.apple.security.hypervisor entitlement — only an exec-script is safe.
    let f = formula();
    assert!(!f.contains("install_symlink"));
    assert!(f.contains("write_exec_script"));
}

#[test]
fn formula_carries_the_three_rewrite_sentinels() {
    // The tap-bump step seds exactly these; drift makes it skip the push.
    let f = formula();
    assert_eq!(
        f.matches("0.0.0-dev").count(),
        2,
        "url + version sentinel lines"
    );
    assert_eq!(
        f.matches(&"0".repeat(64)).count(),
        1,
        "sha256 sentinel line"
    );
    assert!(f.contains("saturn-aarch64-apple.tar.gz"));
}
