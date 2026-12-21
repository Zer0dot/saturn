//! Host capability preflight for `up`.
//!
//! Missing host requirements (KVM + unprivileged user namespaces on Linux,
//! Hypervisor.framework + its entitlement on macOS) otherwise fail deep inside
//! libkrun with raw errnos. This probes them before any fork or pull and
//! reports *every* problem at once, each with its one-line fix.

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

    /// Assert one issue per `(what, fix)` pair, each field holding its substring.
    fn assert_issues(issues: &[Issue], want: &[(&str, &str)]) {
        let whats: Vec<&str> = issues.iter().map(|i| i.what.as_str()).collect();
        assert_eq!(whats.len(), want.len(), "{whats:?}");
        for (i, (what, fix)) in issues.iter().zip(want) {
            assert!(i.what.contains(what), "{:?} lacks {what:?}", i.what);
            assert!(i.fix.contains(fix), "{:?} lacks {fix:?}", i.fix);
        }
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::super::*;
        use super::assert_issues;
        use std::fs;

        const CLONE: &str = "sys/kernel/unprivileged_userns_clone";
        const MAX: &str = "sys/user/max_user_namespaces";
        const APPARMOR: &str = "sys/kernel/apparmor_restrict_unprivileged_userns";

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
        fn each_failed_probe_yields_its_own_fix() {
            let kvm = fake_kvm();
            let missing = Path::new("/nonexistent/kvm");
            // (sysctl files under /proc, KVM node, expected fixes)
            type Case<'a> = (&'a [(&'a str, &'a str)], &'a Path, &'a [(&'a str, &'a str)]);
            let cases: &[Case] = &[
                (&[(CLONE, "1\n"), (MAX, "63963\n")], &kvm, &[]),
                // Non-Debian kernels lack the clone sysctl: not a failure.
                (&[], &kvm, &[]),
                (&[(APPARMOR, "0\n")], &kvm, &[]),
                (&[], missing, &[("KVM is unavailable", "modprobe")]),
                (
                    &[(CLONE, "0\n")],
                    &kvm,
                    &[("", "unprivileged_userns_clone=1")],
                ),
                (&[(MAX, "0\n")], &kvm, &[("", "max_user_namespaces=15000")]),
                (
                    &[(APPARMOR, "1\n")],
                    &kvm,
                    &[("", "apparmor_restrict_unprivileged_userns=0")],
                ),
            ];
            for (entries, kvm, want) in cases {
                assert_issues(&check_at(&fake_proc(entries), kvm), want);
            }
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
            assert_issues(&check_at(&fake_proc(&[]), &kvm), &[("", "usermod -aG kvm")]);
        }

        #[test]
        fn reports_every_issue_at_once() {
            // Stable order: KVM first (hardest requirement), then the userns trio.
            let proc_root = fake_proc(&[(CLONE, "0"), (MAX, "0"), (APPARMOR, "1")]);
            assert_issues(
                &check_at(&proc_root, Path::new("/nonexistent/kvm")),
                &[
                    ("KVM is unavailable", "enable VT-x/AMD-V"),
                    ("unprivileged_userns_clone", ""),
                    ("max_user_namespaces", ""),
                    ("AppArmor", ""),
                ],
            );
        }
    }

    const SIGNED_WITH_ENTITLEMENT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <plist version=\"1.0\"><dict>\
        <key>com.apple.security.hypervisor</key><true/>\
        </dict></plist>";

    #[test]
    fn mac_checks_flag_each_missing_requirement_and_skip_failed_probes() {
        let signed = Some(SIGNED_WITH_ENTITLEMENT);
        // Signed, but without the hypervisor entitlement.
        let unentitled = Some(
            "<plist version=\"1.0\"><dict>\
            <key>com.apple.security.network.client</key><true/></dict></plist>",
        );
        // Unsigned: codesign dumps only a diagnostic, no plist.
        let unsigned = Some("/opt/saturn/bin/saturn-selfhost: code object is not signed at all");
        let entitlement = "com.apple.security.hypervisor entitlement";
        // (arch, kern.hv_support, entitlements dump, expected issues)
        type Case<'a> = (
            &'a str,
            Option<&'a str>,
            Option<&'a str>,
            &'a [(&'a str, &'a str)],
        );
        let cases: &[Case] = &[
            ("aarch64", Some("1"), signed, &[]),
            // A `None` probe means the tool was unavailable: skipped, not failed.
            ("aarch64", None, signed, &[]),
            ("aarch64", Some("1"), None, &[]),
            (
                "x86_64",
                Some("1"),
                signed,
                &[("x86_64", "Saturn self-host on macOS requires Apple Silicon")],
            ),
            ("aarch64", Some("0"), signed, &[("kern.hv_support", "")]),
            ("aarch64", Some("1"), unentitled, &[(entitlement, "")]),
            ("aarch64", Some("1"), unsigned, &[(entitlement, "")]),
            // Stable order: architecture, then the hypervisor, then the entitlement.
            (
                "x86_64",
                Some("0"),
                Some("not signed at all"),
                &[
                    ("x86_64", ""),
                    ("Hypervisor.framework", ""),
                    (entitlement, ""),
                ],
            ),
        ];
        for (arch, hv, ents, want) in cases {
            assert_issues(&check_mac_at(arch, *hv, *ents), want);
        }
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
    fn report_lists_all_issues_with_fixes() {
        let issue = |what: &str, fix: &str| Issue {
            what: what.into(),
            fix: fix.into(),
        };
        let err = report(vec![issue("a", "fix-a"), issue("b", "fix-b")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("can't boot the microVM yet"));
        assert!(err.contains("a — fix: fix-a"));
        assert!(err.contains("b — fix: fix-b"));
        assert!(report(vec![]).is_ok());
    }
}
