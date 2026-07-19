//! Host capability preflight for `up`.
//!
//! The hard host requirements fail deep inside libkrun with raw errnos when
//! absent: KVM + unprivileged user namespaces on Linux, Hypervisor.framework +
//! the hypervisor entitlement on macOS. This module probes them up front
//! (before the browser fork, any privilege dance, and any image pull) and
//! reports *every* problem at once, each with the one-line fix, so a user on a
//! fresh machine never sees a bare EPERM.

#[cfg(target_os = "linux")]
use std::io::ErrorKind;
#[cfg(target_os = "linux")]
use std::path::Path;

use anyhow::Result;

/// One failed host check: what is wrong, and the command that fixes it.
struct Issue {
    what: String,
    fix: String,
}

/// Bail with all discovered issues, one per line; `Ok` when there are none.
fn report(issues: Vec<Issue>) -> Result<()> {
    if issues.is_empty() {
        return Ok(());
    }
    let mut report = String::from("this machine can't boot the microVM yet:");
    for i in &issues {
        report.push_str(&format!("\n  - {} — fix: {}", i.what, i.fix));
    }
    anyhow::bail!(report);
}

/// Probe the real host. Bails with all discovered issues, one per line.
#[cfg(target_os = "linux")]
pub fn check_up() -> Result<()> {
    report(check_at(Path::new("/proc"), Path::new("/dev/kvm")))
}

/// Probe the real host. Bails with all discovered issues, one per line.
#[cfg(target_os = "macos")]
pub fn check_up() -> Result<()> {
    report(check_mac_at(
        std::env::consts::ARCH,
        mac::sysctl_value("kern.hv_support").as_deref(),
        mac::codesign_entitlements().as_deref(),
    ))
}

/// Pure core: every probe goes through `proc_root` (a `/proc` stand-in) and
/// `kvm_dev` (a `/dev/kvm` stand-in) so tests exercise it against fake trees.
#[cfg(target_os = "linux")]
fn check_at(proc_root: &Path, kvm_dev: &Path) -> Vec<Issue> {
    let mut issues = Vec::new();

    // KVM: existence and rw-openability are separate failures with separate
    // fixes (missing module/virt vs. group membership).
    if !kvm_dev.exists() {
        issues.push(Issue {
            what: format!("{} not found — KVM is unavailable", kvm_dev.display()),
            fix: "enable VT-x/AMD-V in firmware and load the module (sudo modprobe \
                  kvm_intel or kvm_amd); on a cloud VM pick a nested-virt instance type"
                .into(),
        });
    } else if let Err(e) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm_dev)
    {
        if e.kind() == ErrorKind::PermissionDenied {
            issues.push(Issue {
                what: format!("no read/write access to {}", kvm_dev.display()),
                fix: "sudo usermod -aG kvm $USER, then log out and back in".into(),
            });
        }
        // Other open errors (e.g. ENXIO on exotic nodes) aren't diagnosable here;
        // existence already passed, let libkrun surface them.
    }

    // Debian-lineage kernels gate userns behind this sysctl; absent elsewhere.
    let userns_clone = proc_root.join("sys/kernel/unprivileged_userns_clone");
    if read_trimmed(&userns_clone).as_deref() == Some("0") {
        issues.push(Issue {
            what: "unprivileged user namespaces are disabled \
                   (kernel.unprivileged_userns_clone = 0)"
                .into(),
            fix: "sudo sysctl -w kernel.unprivileged_userns_clone=1".into(),
        });
    }

    // A zero cap means no namespace can be created at all.
    let max_userns = proc_root.join("sys/user/max_user_namespaces");
    if let Some(v) = read_trimmed(&max_userns) {
        if v.parse::<u64>() == Ok(0) {
            issues.push(Issue {
                what: "user namespace limit is zero (user.max_user_namespaces = 0)".into(),
                fix: "sudo sysctl -w user.max_user_namespaces=15000".into(),
            });
        }
    }

    // Ubuntu 24.04+ AppArmor denies userns creation to unconfined binaries —
    // unshare fails EPERM even though the two sysctls above look fine.
    let apparmor = proc_root.join("sys/kernel/apparmor_restrict_unprivileged_userns");
    if read_trimmed(&apparmor).as_deref() == Some("1") {
        issues.push(Issue {
            what: "AppArmor restricts unprivileged user namespaces \
                   (kernel.apparmor_restrict_unprivileged_userns = 1)"
                .into(),
            fix: "sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 \
                  (Ubuntu 24.04+; persist it via /etc/sysctl.d/99-saturn.conf)"
                .into(),
        });
    }

    issues
}

/// Pure macOS core: probes arrive as strings (`arch`, `sysctl kern.hv_support`,
/// the binary's codesign entitlements dump) so tests exercise it from any host.
/// A `None` probe means the tool itself was unavailable — skipped, not failed.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn check_mac_at(arch: &str, hv_support: Option<&str>, entitlements: Option<&str>) -> Vec<Issue> {
    let mut issues = Vec::new();

    if arch != "aarch64" {
        issues.push(Issue {
            what: format!("this machine's CPU architecture is {arch}"),
            fix: "Saturn self-host on macOS requires Apple Silicon (arm64); \
                  Intel Macs are unsupported"
                .into(),
        });
    }

    match hv_support {
        None | Some("1") => {}
        Some(_) => issues.push(Issue {
            what: "Hypervisor.framework is unavailable (kern.hv_support = 0)".into(),
            fix: "run on Apple Silicon hardware directly — VMs and other \
                  virtualized environments usually lack nested virtualization"
                .into(),
        }),
    }

    // An unsigned binary dumps no entitlements, so the same probe catches both
    // "not signed" and "signed without the entitlement".
    if let Some(dump) = entitlements {
        if !has_hypervisor_entitlement(dump) {
            issues.push(Issue {
                what: "the running binary lacks the com.apple.security.hypervisor \
                       entitlement"
                    .into(),
                fix: "reinstall the packaged release (its binary ships signed with \
                      the entitlement), or re-sign your build: codesign --force \
                      --sign - --entitlements <plist> <binary>"
                    .into(),
            });
        }
    }

    issues
}

/// Whether a codesign entitlements dump grants `com.apple.security.hypervisor`.
/// Plist shape: the `<key>` must be followed by `<true/>` (an explicit
/// `<false/>` denies it).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn has_hypervisor_entitlement(dump: &str) -> bool {
    const KEY: &str = "<key>com.apple.security.hypervisor</key>";
    match dump.find(KEY) {
        Some(pos) => dump[pos + KEY.len()..].trim_start().starts_with("<true/>"),
        None => false,
    }
}

/// Read a sysctl-style file to a trimmed string; `None` when absent/unreadable.
#[cfg(target_os = "linux")]
fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

#[cfg(target_os = "macos")]
mod mac {
    use std::process::Command;

    /// `sysctl -n <name>`, trimmed; `None` when the probe itself fails.
    pub fn sysctl_value(name: &str) -> Option<String> {
        let out = Command::new("sysctl").args(["-n", name]).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The running binary's entitlements dump (codesign writes the plist to
    /// stdout, diagnostics — including "not signed at all" — to stderr; both
    /// matter). `None` when codesign itself can't run.
    pub fn codesign_entitlements() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        let out = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(&exe)
            .output()
            .ok()?;
        let mut dump = String::from_utf8_lossy(&out.stdout).into_owned();
        dump.push_str(&String::from_utf8_lossy(&out.stderr));
        Some(dump)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::*;
        use std::fs;

        /// Unique scratch dir per test, no external crate. getrandom gives the
        /// suffix so parallel tests never collide.
        fn scratch() -> std::path::PathBuf {
            let mut s = [0u8; 8];
            getrandom::fill(&mut s).unwrap();
            let dir =
                std::env::temp_dir().join(format!("saturn-preflight-test-{}", hex::encode(s)));
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// Fake /proc with the given sysctl files (path-under-proc, contents).
        fn fake_proc(entries: &[(&str, &str)]) -> std::path::PathBuf {
            let root = scratch();
            for (rel, contents) in entries {
                let p = root.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, contents).unwrap();
            }
            root
        }

        /// A regular file stands in for the char device: exists + openable rw.
        fn fake_kvm() -> std::path::PathBuf {
            let p = scratch().join("kvm");
            fs::write(&p, b"").unwrap();
            p
        }

        #[test]
        fn healthy_host_yields_no_issues() {
            let proc_root = fake_proc(&[
                ("sys/kernel/unprivileged_userns_clone", "1\n"),
                ("sys/user/max_user_namespaces", "63963\n"),
            ]);
            assert!(check_at(&proc_root, &fake_kvm()).is_empty());
        }

        #[test]
        fn missing_kvm_names_the_module_fix() {
            let issues = check_at(&fake_proc(&[]), Path::new("/nonexistent/kvm"));
            assert_eq!(issues.len(), 1);
            assert!(issues[0].what.contains("KVM is unavailable"));
            assert!(issues[0].fix.contains("modprobe"));
        }

        #[test]
        fn unreadable_kvm_names_the_group_fix() {
            use std::os::unix::fs::PermissionsExt;
            // Root bypasses file modes; the permission probe can't fail there.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let kvm = fake_kvm();
            fs::set_permissions(&kvm, fs::Permissions::from_mode(0o000)).unwrap();
            let issues = check_at(&fake_proc(&[]), &kvm);
            assert_eq!(issues.len(), 1);
            assert!(issues[0].fix.contains("usermod -aG kvm"));
        }

        #[test]
        fn userns_clone_zero_flagged_absent_skipped() {
            let disabled = fake_proc(&[("sys/kernel/unprivileged_userns_clone", "0\n")]);
            let issues = check_at(&disabled, &fake_kvm());
            assert_eq!(issues.len(), 1);
            assert!(issues[0].fix.contains("unprivileged_userns_clone=1"));

            // Non-Debian kernels don't have the file at all — not a failure.
            assert!(check_at(&fake_proc(&[]), &fake_kvm()).is_empty());
        }

        #[test]
        fn max_user_namespaces_zero_flagged_whitespace_tolerated() {
            let capped = fake_proc(&[("sys/user/max_user_namespaces", "0\n")]);
            let issues = check_at(&capped, &fake_kvm());
            assert_eq!(issues.len(), 1);
            assert!(issues[0].fix.contains("max_user_namespaces=15000"));
        }

        #[test]
        fn apparmor_restriction_flagged_only_when_one() {
            let restricted =
                fake_proc(&[("sys/kernel/apparmor_restrict_unprivileged_userns", "1\n")]);
            let issues = check_at(&restricted, &fake_kvm());
            assert_eq!(issues.len(), 1);
            assert!(issues[0]
                .fix
                .contains("apparmor_restrict_unprivileged_userns=0"));

            let relaxed = fake_proc(&[("sys/kernel/apparmor_restrict_unprivileged_userns", "0\n")]);
            assert!(check_at(&relaxed, &fake_kvm()).is_empty());
        }

        #[test]
        fn reports_every_issue_at_once() {
            // A fully broken host must list all problems in one shot, not fail
            // piecemeal across repeated runs.
            let proc_root = fake_proc(&[
                ("sys/kernel/unprivileged_userns_clone", "0"),
                ("sys/user/max_user_namespaces", "0"),
                ("sys/kernel/apparmor_restrict_unprivileged_userns", "1"),
            ]);
            let issues = check_at(&proc_root, Path::new("/nonexistent/kvm"));
            assert_eq!(issues.len(), 4);
            // Stable order: KVM first (hardest requirement), then the userns trio.
            assert!(issues[0].what.contains("KVM"));
            assert!(issues[1].what.contains("unprivileged_userns_clone"));
            assert!(issues[2].what.contains("max_user_namespaces"));
            assert!(issues[3].what.contains("AppArmor"));
        }
    }

    const SIGNED_WITH_ENTITLEMENT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <plist version=\"1.0\"><dict>\
        <key>com.apple.security.hypervisor</key><true/>\
        </dict></plist>";

    #[test]
    fn healthy_mac_yields_no_issues() {
        let issues = check_mac_at("aarch64", Some("1"), Some(SIGNED_WITH_ENTITLEMENT));
        assert!(issues.is_empty());
    }

    #[test]
    fn intel_arch_is_flagged() {
        let issues = check_mac_at("x86_64", Some("1"), Some(SIGNED_WITH_ENTITLEMENT));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].what.contains("x86_64"));
        assert!(issues[0].fix.contains("Apple Silicon"));
    }

    #[test]
    fn missing_hv_support_is_flagged_probe_failure_skipped() {
        let issues = check_mac_at("aarch64", Some("0"), Some(SIGNED_WITH_ENTITLEMENT));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].what.contains("kern.hv_support"));

        // A failed sysctl probe must not fabricate an issue.
        assert!(check_mac_at("aarch64", None, Some(SIGNED_WITH_ENTITLEMENT)).is_empty());
    }

    #[test]
    fn missing_entitlement_and_unsigned_binary_are_flagged() {
        // Signed, but without the hypervisor entitlement.
        let unentitled = "<plist version=\"1.0\"><dict>\
            <key>com.apple.security.network.client</key><true/></dict></plist>";
        let issues = check_mac_at("aarch64", Some("1"), Some(unentitled));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].what.contains("com.apple.security.hypervisor"));

        // Unsigned: codesign dumps only a diagnostic, no plist.
        let unsigned = "/opt/saturn/bin/saturn-selfhost: code object is not signed at all";
        assert_eq!(check_mac_at("aarch64", Some("1"), Some(unsigned)).len(), 1);

        // codesign itself unavailable: skipped, not failed.
        assert!(check_mac_at("aarch64", Some("1"), None).is_empty());
    }

    #[test]
    fn entitlement_parser_requires_true_value() {
        assert!(has_hypervisor_entitlement(SIGNED_WITH_ENTITLEMENT));
        // Whitespace between key and value is fine (pretty-printed plists).
        assert!(has_hypervisor_entitlement(
            "<key>com.apple.security.hypervisor</key>\n\t<true/>"
        ));
        // An explicit false denies.
        assert!(!has_hypervisor_entitlement(
            "<key>com.apple.security.hypervisor</key><false/>"
        ));
        assert!(!has_hypervisor_entitlement(""));
    }

    #[test]
    fn broken_mac_reports_every_issue_at_once() {
        let issues = check_mac_at("x86_64", Some("0"), Some("not signed at all"));
        assert_eq!(issues.len(), 3);
        // Stable order: architecture first (hardest requirement), then the
        // hypervisor, then the entitlement.
        assert!(issues[0].what.contains("x86_64"));
        assert!(issues[1].what.contains("Hypervisor.framework"));
        assert!(issues[2].what.contains("entitlement"));
    }

    #[test]
    fn report_lists_all_issues_with_fixes() {
        let err = report(vec![
            Issue {
                what: "a".into(),
                fix: "fix-a".into(),
            },
            Issue {
                what: "b".into(),
                fix: "fix-b".into(),
            },
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("can't boot the microVM yet"));
        assert!(err.contains("a — fix: fix-a"));
        assert!(err.contains("b — fix: fix-b"));
        assert!(report(vec![]).is_ok());
    }
}
