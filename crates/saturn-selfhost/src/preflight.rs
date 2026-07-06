//! Host capability preflight for `up`.
//!
//! The two hard host requirements — KVM and unprivileged user namespaces — fail
//! deep inside libkrun / `unshare` with raw errnos when absent. This module
//! probes them up front (before the browser fork, the userns re-exec, and any
//! image pull) and reports *every* problem at once, each with the one-line fix,
//! so a user on a fresh machine never sees a bare EPERM.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Result};

/// One failed host check: what is wrong, and the command that fixes it.
struct Issue {
    what: String,
    fix: String,
}

/// Probe the real host. Bails with all discovered issues, one per line.
pub fn check_up() -> Result<()> {
    let issues = check_at(Path::new("/proc"), Path::new("/dev/kvm"));
    if issues.is_empty() {
        return Ok(());
    }
    let mut report = String::from("this machine can't boot the microVM yet:");
    for i in &issues {
        report.push_str(&format!("\n  - {} — fix: {}", i.what, i.fix));
    }
    bail!(report);
}

/// Pure core: every probe goes through `proc_root` (a `/proc` stand-in) and
/// `kvm_dev` (a `/dev/kvm` stand-in) so tests exercise it against fake trees.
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

/// Read a sysctl-style file to a trimmed string; `None` when absent/unreadable.
fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Unique scratch dir per test, no external crate. getrandom gives the suffix
    /// so parallel tests never collide.
    fn scratch() -> std::path::PathBuf {
        let mut s = [0u8; 8];
        getrandom::fill(&mut s).unwrap();
        let dir = std::env::temp_dir().join(format!("saturn-preflight-test-{}", hex::encode(s)));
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

    #[cfg(unix)]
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
        let restricted = fake_proc(&[("sys/kernel/apparmor_restrict_unprivileged_userns", "1\n")]);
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
