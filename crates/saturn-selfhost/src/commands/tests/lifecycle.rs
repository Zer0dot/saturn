use super::*;

#[test]
fn bind_exposure_warning_fires_only_off_loopback() {
    assert!(bind_exposure_warning(Ipv4Addr::LOCALHOST, 8080).is_none());
    let w = bind_exposure_warning(Ipv4Addr::UNSPECIFIED, 8080).unwrap();
    assert!(w.contains("--bind 0.0.0.0"));
    assert!(w.contains("every interface"));
    assert!(w.contains(":8080"));
    assert!(w.contains("no authentication"));
    let w = bind_exposure_warning(Ipv4Addr::new(100, 64, 0, 5), 9000).unwrap();
    assert!(w.contains("http://100.64.0.5:9000"));
    assert!(w.contains("no authentication"));
}

#[test]
fn test_cfg_run_dir_is_hermetic() {
    // precheck's is_running probes run_dir's pidfile; a real path lets a
    // live VM on the host machine leak into the suite.
    assert!(!test_cfg().run_dir.exists());
}

#[test]
fn precheck_refuses_a_held_port_and_names_the_loopback_shadow() {
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let cfg = Config { port, ..test_cfg() };
    let err = precheck_up(&cfg).unwrap_err().to_string();
    // The message must name the host-loopback shadow, not just "in use", so the
    // fix (stop the dev stack / rebind) is actionable.
    assert!(err.contains("host-loopback"), "message: {err}");
    assert!(err.contains("--port"));
}

/// A bind address the host doesn't have (typo, or a tailnet IP before the
/// interface is up) must not be reported as "already held" — that names
/// the wrong remedy (stopping a process instead of fixing the address).
#[test]
fn precheck_probes_every_forward_plus_loopback_for_a_wildcard_bind() {
    let mut cfg = test_cfg();
    assert_eq!(precheck_probe_addrs(&cfg), vec![Ipv4Addr::LOCALHOST]);
    cfg.bind = Ipv4Addr::UNSPECIFIED;
    assert_eq!(
        precheck_probe_addrs(&cfg),
        vec![Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST]
    );
    cfg.bind = Ipv4Addr::new(100, 64, 0, 5);
    assert_eq!(
        precheck_probe_addrs(&cfg),
        vec![Ipv4Addr::LOCALHOST, Ipv4Addr::new(100, 64, 0, 5)]
    );
}
#[test]
fn precheck_reports_an_unassignable_bind_distinctly_from_busy() {
    // Port 0: the OS always has a free ephemeral port, so the loopback leg
    // of the probe passes without binding-then-dropping a fixed port a
    // parallel test could grab in between. `bind()` rejects TEST-NET-1
    // (never assigned to a real interface) on the address, before port
    // allocation, so this is deterministic even at port 0.
    let cfg = Config {
        port: 0,
        bind: Ipv4Addr::new(192, 0, 2, 1), // TEST-NET-1: never assigned
        ..test_cfg()
    };
    let err = precheck_up(&cfg).unwrap_err().to_string();
    assert!(err.contains("not assigned to this host"), "message: {err}");
    assert!(err.contains("SATURN_BIND"));
    assert!(!err.contains("already held"));
}

#[test]
fn status_labels_map_running_and_health() {
    assert_eq!(running_label(true), "running");
    assert_eq!(running_label(false), "not running");
    assert_eq!(health_label(true), "healthy");
    assert_eq!(health_label(false), "unreachable");
}

#[test]
fn image_version_extracts_tag_not_port() {
    assert_eq!(
        image_version("ghcr.io/zer0dot/saturn-tenant:latest"),
        "latest"
    );
    assert_eq!(
        image_version("ghcr.io/zer0dot/saturn-tenant:v1.2.3"),
        "v1.2.3"
    );
    // A registry host:port with no tag must not report the port as a version.
    assert_eq!(
        image_version("localhost:5000/saturn-tenant"),
        "localhost:5000/saturn-tenant"
    );
    // Untagged → whole ref.
    assert_eq!(image_version("saturn-tenant"), "saturn-tenant");
    // A digest-pinned ref has no tag; report the whole ref, never the digest
    // hex (which `rsplit_once(':')` would otherwise surface as a "version").
    assert_eq!(
        image_version("ghcr.io/zer0dot/saturn-tenant@sha256:abc123"),
        "ghcr.io/zer0dot/saturn-tenant@sha256:abc123"
    );
    assert_eq!(
        image_version("localhost:5000/saturn-tenant@sha256:abc123"),
        "localhost:5000/saturn-tenant@sha256:abc123"
    );
}

#[test]
fn recorded_version_beats_the_tag_proxy_in_status() {
    let dir = tmp_scratch();
    let mut cfg = test_cfg();
    cfg.image_dir = dir.join("rootfs");
    cfg.image = "ghcr.io/zer0dot/saturn-tenant:latest".into();
    // No record yet → the tag proxy.
    assert_eq!(status_version(&cfg), "latest");
    std::fs::write(cfg.image_version_file(), "0.3.1\n").unwrap();
    assert_eq!(status_version(&cfg), "0.3.1");
    // A blank record reads as absent, not as an empty version.
    std::fs::write(cfg.image_version_file(), "  \n").unwrap();
    assert_eq!(status_version(&cfg), "latest");
}

#[test]
fn selfupdate_summary_covers_every_outcome_and_stays_nonfatal() {
    use crate::selfupdate::Outcome;
    let s = selfupdate_summary(&Ok(Outcome::Updated {
        from: "0.2.15".into(),
        to: "0.2.18".into(),
    }));
    assert_eq!(
        s,
        "launcher updated 0.2.15 → 0.2.18 (takes effect on the next saturn command)"
    );
    let s = selfupdate_summary(&Ok(Outcome::UpToDate {
        version: "0.2.18".into(),
    }));
    assert_eq!(s, "launcher 0.2.18 is current");
    assert!(selfupdate_summary(&Ok(Outcome::Brew)).contains("brew upgrade saturn"));
    let s = selfupdate_summary(&Ok(Outcome::ExtractAndRun));
    assert!(s.contains("extracted AppImage"));
    assert!(s.contains("install.sh"), "remedy must match the Err arm's");
    assert!(selfupdate_summary(&Ok(Outcome::Unmanaged)).contains("not a release install"));
    assert!(selfupdate_summary(&Ok(Outcome::UnsupportedPlatform)).contains("no launcher"));
    let s = selfupdate_summary(&Err(anyhow::anyhow!("dns broke")));
    assert!(s.starts_with("warning:"), "{s}");
    assert!(s.contains("dns broke"));
    assert!(s.contains("install.sh"));
}

#[test]
fn update_bails_while_the_vm_is_running() {
    let dir = tmp_scratch();
    let mut cfg = test_cfg();
    cfg.run_dir = dir.clone();
    // This test's own pid is provably alive; 0 start-time skips the
    // recycled-pid check.
    std::fs::write(dir.join("vm.pid"), format!("{} 0", std::process::id())).unwrap();
    let err = update(&cfg).unwrap_err();
    assert!(err.to_string().contains("saturn down"), "{err}");
}

#[test]
fn update_flow_runs_selfupdate_despite_pull_failure_and_propagates_it() {
    use std::cell::Cell;
    let ran = Cell::new(false);
    let (line, warn, out) = update_flow(Err(anyhow::anyhow!("registry down")), || {
        ran.set(true);
        Ok(crate::selfupdate::Outcome::UpToDate {
            version: "0.2.18".into(),
        })
    });
    assert!(ran.get(), "self-update must run even when the pull failed");
    assert!(!warn);
    assert_eq!(line, "launcher 0.2.18 is current");
    assert!(out.is_err(), "the pull error must still fail the command");
}

#[test]
fn update_flow_warns_on_selfupdate_failure_without_failing() {
    let (line, warn, out) = update_flow(Ok("0.2.18".into()), || Err(anyhow::anyhow!("boom")));
    assert!(warn);
    assert!(line.starts_with("warning:"));
    assert!(out.is_ok(), "a self-update failure must not fail `update`");
}

#[test]
fn launcher_line_matches_the_smoke_grep_shape() {
    let line = launcher_line();
    assert!(line.starts_with("launcher : "), "{line}");
    assert_eq!(line, format!("launcher : {}", env!("SATURN_VERSION")));
}

#[test]
fn skew_line_gates_on_release_install() {
    assert!(skew_line(true, "0.2.15", Some("0.2.18")).is_some());
    assert!(skew_line(false, "0.2.15", Some("0.2.18")).is_none());
    assert!(skew_line(true, "0.2.15", None).is_none());
}

#[test]
fn full_version_report_carries_launcher_and_image_lines() {
    let dir = tmp_scratch();
    let mut cfg = test_cfg();
    cfg.image_dir = dir.join("rootfs");
    let report = full_version_report(&cfg);
    let mut lines = report.lines();
    assert!(lines.next().unwrap().starts_with("saturn-selfhost "));
    assert!(lines.next().unwrap().starts_with("saturn image "));
    assert!(lines.next().is_none());
}

#[test]
fn version_skew_warns_only_when_launcher_is_older() {
    assert!(version_skew_warning("0.2.15", "0.2.18").is_some());
    assert!(version_skew_warning("0.2.18", "0.2.18").is_none());
    assert!(version_skew_warning("0.3.0", "0.2.18").is_none());
    // Unparseable versions (dev builds, unrecorded images) never warn.
    assert!(version_skew_warning("dev", "0.2.18").is_none());
    assert!(version_skew_warning("0.2.15", "unknown").is_none());
}

#[test]
fn image_version_report_distinguishes_recorded_unrecorded_and_missing() {
    let dir = tmp_scratch();
    let mut cfg = test_cfg();
    cfg.image_dir = dir.join("rootfs");
    // Nothing pulled yet.
    assert_eq!(
        image_version_report(&cfg),
        "saturn image none (run 'saturn up' to pull one)"
    );
    // A rootfs without a record: pulled by a launcher predating recording.
    std::fs::create_dir_all(cfg.image_dir.join("etc")).unwrap();
    assert_eq!(
        image_version_report(&cfg),
        "saturn image unknown (pulled by an older launcher; run 'saturn update')"
    );
    std::fs::write(cfg.image_version_file(), "0.2.0\n").unwrap();
    assert_eq!(image_version_report(&cfg), "saturn image 0.2.0");
}

#[test]
fn nuke_refuses_root_relative_or_home() {
    let home = Path::new("/home/u");
    assert!(is_dangerous_data_dir(Path::new("/"), Some(home)).unwrap());
    assert!(is_dangerous_data_dir(Path::new("relative/dir"), Some(home)).unwrap());
    assert!(is_dangerous_data_dir(home, Some(home)).unwrap());
    // The real default is safe.
    assert!(!is_dangerous_data_dir(Path::new("/home/u/.saturn"), Some(home)).unwrap());
}

#[cfg(unix)]
#[test]
fn desloppify_i_home_aliases_fail_before_shutdown_or_secret_removal() {
    use std::cell::Cell;
    use std::os::unix::fs::symlink;

    let temporary = tmp_scratch();
    let home = temporary.join("home");
    fs::create_dir_all(home.join("child")).unwrap();
    fs::write(home.join("keep"), b"persistent home bytes").unwrap();
    let alias = temporary.join("alias");
    symlink(home.join("child"), &alias).unwrap();
    let mut cfg = test_cfg();
    cfg.secrets_file = temporary.join("secrets.env");
    cfg.run_dir = temporary.join("run");
    fs::create_dir_all(cfg.boot_dir()).unwrap();
    fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
    fs::write(cfg.boot_dir().join("env.sh"), b"synthetic boot secret").unwrap();
    fs::write(cfg.boot_env_image(), b"synthetic boot image").unwrap();
    for data_dir in [home.join("child/.."), alias.join(".."), home.join(".")] {
        cfg.data_dir = data_dir;
        let stopped = Cell::new(false);
        let result = nuke_with_shutdown(&cfg, Some(&home), || {
            stopped.set(true);
            Ok(())
        });
        assert!(result.is_err(), "accepted {}", cfg.data_dir.display());
        assert!(!stopped.get());
        assert_eq!(
            fs::read(&cfg.secrets_file).unwrap(),
            b"synthetic stored secret"
        );
        assert_eq!(
            fs::read(cfg.boot_dir().join("env.sh")).unwrap(),
            b"synthetic boot secret"
        );
        assert_eq!(
            fs::read(cfg.boot_env_image()).unwrap(),
            b"synthetic boot image"
        );
        assert_eq!(
            fs::read(home.join("keep")).unwrap(),
            b"persistent home bytes"
        );
    }
    fs::remove_dir_all(temporary).unwrap();
}

#[cfg(unix)]
#[test]
fn desloppify_i_root_aliases_are_checked_without_deleting_them() {
    let temporary = tmp_scratch();
    let alias = temporary.join("root");
    std::os::unix::fs::symlink("/", &alias).unwrap();
    assert!(is_dangerous_data_dir(&alias.join("."), None).unwrap());
    assert!(is_dangerous_data_dir(&alias.join(".."), None).unwrap());
    assert!(!is_dangerous_data_dir(&alias, None).unwrap());
    fs::remove_file(alias).unwrap();
    fs::remove_dir(temporary).unwrap();
}

#[cfg(unix)]
#[test]
fn desloppify_i_final_symlink_is_removed_without_deleting_its_target() {
    use std::cell::Cell;

    let temporary = tmp_scratch();
    let home = temporary.join("home");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("keep"), b"persistent home bytes").unwrap();
    let mut cfg = test_cfg();
    cfg.data_dir = temporary.join("data-link");
    cfg.secrets_file = temporary.join("secrets.env");
    cfg.run_dir = temporary.join("run");
    std::os::unix::fs::symlink(&home, &cfg.data_dir).unwrap();
    fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
    let stopped = Cell::new(false);
    nuke_with_shutdown(&cfg, Some(&home), || {
        assert!(cfg
            .data_dir
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(cfg.secrets_file.exists());
        stopped.set(true);
        Ok(())
    })
    .unwrap();
    assert!(stopped.get());
    assert!(fs::symlink_metadata(&cfg.data_dir).is_err());
    assert!(!cfg.secrets_file.exists());
    assert_eq!(
        fs::read(home.join("keep")).unwrap(),
        b"persistent home bytes"
    );
    let parent_alias = temporary.join("home-alias");
    std::os::unix::fs::symlink(&home, &parent_alias).unwrap();
    cfg.data_dir = parent_alias.join(".saturn");
    fs::create_dir(&cfg.data_dir).unwrap();
    fs::write(cfg.data_dir.join("data"), b"disposable state").unwrap();
    nuke_with_shutdown(&cfg, Some(&home), || Ok(())).unwrap();
    assert!(!home.join(".saturn").exists());
    assert_eq!(
        fs::read(home.join("keep")).unwrap(),
        b"persistent home bytes"
    );
    fs::remove_dir_all(temporary).unwrap();
}

#[cfg(unix)]
#[test]
fn desloppify_i_unresolvable_traversal_fails_before_shutdown() {
    let temporary = tmp_scratch();
    let alias = temporary.join("loop");
    std::os::unix::fs::symlink(&alias, &alias).unwrap();
    let mut cfg = test_cfg();
    cfg.data_dir = alias.join("data");
    cfg.secrets_file = temporary.join("secrets.env");
    cfg.run_dir = temporary.join("run");
    fs::write(&cfg.secrets_file, b"synthetic stored secret").unwrap();
    assert!(nuke_with_shutdown(&cfg, None, || panic!("shutdown before preflight")).is_err());
    assert_eq!(
        fs::read(&cfg.secrets_file).unwrap(),
        b"synthetic stored secret"
    );
    fs::remove_file(alias).unwrap();
    fs::remove_dir_all(temporary).unwrap();
}

#[test]
fn boot_env_is_cleaned_only_after_health_resolves() {
    use std::cell::RefCell;
    // Records the order of "health" vs "cleanup"; the guest sources env.sh
    // during boot, so cleanup must never precede the health probe.
    let events: RefCell<Vec<&str>> = RefCell::new(Vec::new());
    let healthy = await_health_then_cleanup(
        Path::new("/run/boot"),
        || {
            events.borrow_mut().push("health");
            true
        },
        |_| events.borrow_mut().push("cleanup"),
    );
    assert!(healthy);
    assert_eq!(*events.borrow(), ["health", "cleanup"]);
}

#[test]
fn boot_env_is_cleaned_even_when_health_times_out() {
    use std::cell::Cell;
    let cleaned = Cell::new(false);
    let healthy =
        await_health_then_cleanup(Path::new("/run/boot"), || false, |_| cleaned.set(true));
    assert!(!healthy, "timeout path must report unhealthy");
    assert!(
        cleaned.get(),
        "secrets must be dropped on the timeout path too"
    );
}
