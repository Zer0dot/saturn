use super::*;

#[test]
fn spec_maps_host_port_to_guest_8080() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps[0],
        PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: 9000,
            guest: 8080
        }
    );
}

#[test]
fn codex_sign_in_adds_the_registered_callback_forward_and_env() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 1455,
                guest: 1455
            },
        ]
    );
    assert!(spec
        .env
        .iter()
        .any(|(k, v)| k == "SATURN_SELFHOST__CODEX_OAUTH" && v == "true"));
    assert!(!spec
        .env
        .iter()
        .any(|(key, _)| key == "SATURN_SELFHOST__CLAUDE_OAUTH"));
}

/// The Codex callback forward is fixed by OpenAI's client registration to
/// `localhost:1455` — it must never follow a non-loopback app bind.
#[test]
fn codex_forward_stays_loopback_when_app_bind_is_unspecified() {
    let cfg = Config {
        bind: Ipv4Addr::UNSPECIFIED,
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![
            PortMap {
                bind: Ipv4Addr::UNSPECIFIED,
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 1455,
                guest: 1455
            },
        ]
    );
}

/// `bind` isn't persisted, so a later bare command always defaults back to
/// loopback — the loopback forward must stay up under a non-loopback
/// `--bind`, or that later probe reads a live guest as down.
#[test]
fn non_loopback_bind_adds_a_forward_without_dropping_loopback() {
    let cfg = Config {
        bind: Ipv4Addr::new(192, 168, 1, 10),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::new(192, 168, 1, 10),
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 1455,
                guest: 1455
            },
        ]
    );
}

/// `127.0.0.2` is loopback-range but not the exact address `status`/
/// `precheck_up` probe — it needs its own forward alongside 127.0.0.1, and
/// (being loopback) no exposure warning.
#[test]
fn other_loopback_bind_adds_a_forward_and_warns_not() {
    let cfg = Config {
        bind: Ipv4Addr::new(127, 0, 0, 2),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::new(127, 0, 0, 2),
                host: 9000,
                guest: 8080
            },
            PortMap {
                bind: Ipv4Addr::LOCALHOST,
                host: 1455,
                guest: 1455
            },
        ]
    );
    assert!(bind_exposure_warning(cfg.bind, cfg.port).is_none());
}

/// Duplicate host ports make passt/gvproxy refuse to start, so the app
/// port wins — and the flag must go with the forward, or the guest offers
/// a sign-in whose callback lands on Caddy instead of the listener.
#[test]
fn serving_the_app_on_the_callback_port_disables_the_sign_in() {
    let cfg = Config {
        port: 1455,
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: 1455,
            guest: 8080
        }]
    );
    assert!(!spec
        .env
        .iter()
        .any(|(k, _)| k == "SATURN_SELFHOST__CODEX_OAUTH"));
}

/// The forward and the runtime flag ship together: a guest that advertises
/// the sign-in with no forward would hang the browser on the callback.
#[test]
fn codex_sign_in_off_drops_both_the_forward_and_the_env() {
    let cfg = Config {
        codex_oauth: false,
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert_eq!(
        spec.port_maps,
        vec![PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: 9000,
            guest: 8080
        }]
    );
    assert!(!spec
        .env
        .iter()
        .any(|(k, _)| k == "SATURN_SELFHOST__CODEX_OAUTH"));
}

/// passt exits if it can't bind the forward, which would take the whole
/// VM down — so a busy 1455 drops the feature rather than the boot.
#[test]
fn a_busy_callback_port_drops_the_sign_in() {
    assert!(!codex_survives_port_check(true, true));
    assert!(codex_survives_port_check(true, false));
    assert!(!codex_survives_port_check(false, false));
    // The feature being off must not depend on the port being free.
    assert!(!codex_survives_port_check(false, true));
}

/// Pins the wiring, not just the predicate: `build_vm_spec` is the only
/// caller that consults the real port. Forwarding a busy one takes passt
/// — and the whole VM — down at boot; never forwarding a free one ships
/// the feature dead. Both halves in one test: they contend for 1455.
#[test]
fn build_vm_spec_forwards_1455_only_while_it_is_free() {
    let cfg = Config {
        codex_oauth: true,
        ..test_cfg()
    };
    let forwards = |spec: &VmSpec| {
        spec.port_maps.contains(&PortMap {
            bind: Ipv4Addr::LOCALHOST,
            host: CODEX_CALLBACK_PORT,
            guest: CODEX_CALLBACK_PORT,
        }) && spec
            .env
            .iter()
            .any(|(k, v)| k == "SATURN_SELFHOST__CODEX_OAUTH" && v == "true")
    };

    let held = std::net::TcpListener::bind(("127.0.0.1", CODEX_CALLBACK_PORT)).ok();
    assert!(
        !forwards(&build_vm_spec(&cfg, &fixed_secrets(), Path::new("/rootfs"))),
        "a held callback port must not be forwarded"
    );

    // Skip the positive half if the bind failed — something outside the
    // test holds 1455, so releasing it is not ours to do.
    if held.is_some() {
        drop(held);
        assert!(
            forwards(&build_vm_spec(&cfg, &fixed_secrets(), Path::new("/rootfs"))),
            "a free callback port must be forwarded, or the feature ships dead"
        );
    }
}

#[test]
fn spec_wires_passt_sock_and_pidfile_from_config() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let NetSpec::Passt(passt) = &spec.net else {
        panic!("linux spec must use the passt backend");
    };
    assert_eq!(
        passt.sock,
        PathBuf::from("/nonexistent/run/saturn-selfhost/passt.sock")
    );
    assert_eq!(
        passt.pid_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/passt.pid")
    );
    // Not vm.log: libkrun truncates the console log at VM start, which
    // would wipe passt's startup lines from a shared file.
    assert_eq!(
        passt.log_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/passt.log")
    );
}

#[test]
fn mac_spec_wires_gvproxy_backend_from_config() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
    let NetSpec::Gvproxy(gv) = &spec.net else {
        panic!("macos spec must use the gvproxy backend");
    };
    assert_eq!(
        gv.vfkit_sock,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy-net.sock")
    );
    assert_eq!(
        gv.api_sock,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy-api.sock")
    );
    assert_eq!(
        gv.config_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.yaml")
    );
    assert_eq!(
        gv.pid_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.pid")
    );
    // Not vm.log: libkrun truncates the console log at VM start, which
    // would wipe gvproxy's startup lines from a shared file.
    assert_eq!(
        gv.log_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.log")
    );
}

#[test]
fn init_script_resolvers_are_per_backend() {
    // Linux keeps the exact public-resolver seed; macOS leads with gvproxy's
    // gateway DNS. Both scripts stay clear of the other backend's subnet.
    let linux = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let script = linux.entrypoint.last().unwrap();
    assert!(
        script.contains("printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf; ")
    );
    assert!(!script.contains("192.168.127"));

    let mac = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "macos");
    let script = mac.entrypoint.last().unwrap();
    assert!(script.contains("nameserver 192.168.127.1"));
    assert!(!script.contains("172.16.0"));
}

#[test]
fn init_script_configures_netns_before_unmounting_boot_share() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let script = spec.entrypoint.last().unwrap();
    let source = script.find(". /run/saturn-boot/env.sh").unwrap();
    let netcfg = script.find("python3 /run/saturn-boot/netcfg.py").unwrap();
    let umount = script.find("umount /run/saturn-boot").unwrap();
    // netcfg runs while the boot share is still mounted (after sourcing env,
    // before the unmount) — best-effort, so it must never abort init.
    assert!(source < netcfg && netcfg < umount);
    let tail = &script[netcfg..umount];
    assert!(
        tail.contains("|| true"),
        "netcfg failure must not abort boot"
    );
}

#[test]
fn resolve_passt_prefers_env_then_appdir_then_path() {
    // Explicit override wins verbatim.
    let p = resolve_passt(
        |k| (k == "SATURN_PASST").then(|| "/opt/passt".into()),
        None,
        |_| false,
    );
    assert_eq!(p, PathBuf::from("/opt/passt"));

    // AppDir bundle preferred when present.
    let p = resolve_passt(
        |k| (k == "APPDIR").then(|| "/mnt".into()),
        None,
        |p| p == Path::new("/mnt/usr/bin/passt"),
    );
    assert_eq!(p, PathBuf::from("/mnt/usr/bin/passt"));

    // Falls through to PATH.
    let p = resolve_passt(
        |k| (k == "PATH").then(|| "/usr/bin:/bin".into()),
        None,
        |p| p == Path::new("/usr/bin/passt"),
    );
    assert_eq!(p, PathBuf::from("/usr/bin/passt"));

    // Bare name when nothing resolves (preserves a plain not-found failure).
    assert_eq!(
        resolve_passt(|_| None, None, |_| false),
        PathBuf::from("passt")
    );
}

#[test]
fn resolve_gvproxy_prefers_env_then_bundle_then_path() {
    // Explicit override wins verbatim.
    let p = resolve_gvproxy(
        |k| (k == "SATURN_GVPROXY").then(|| "/opt/gvproxy".into()),
        None,
        |_| false,
    );
    assert_eq!(p, PathBuf::from("/opt/gvproxy"));

    // Bundled copy at ../libexec (the real tarball / brew keg layout) —
    // preferred even when a sibling gvproxy also exists.
    let p = resolve_gvproxy(
        |_| None,
        Some(Path::new("/opt/saturn/bin")),
        |p| {
            p == Path::new("/opt/saturn/bin/../libexec/gvproxy")
                || p == Path::new("/opt/saturn/bin/gvproxy")
        },
    );
    assert_eq!(p, PathBuf::from("/opt/saturn/bin/../libexec/gvproxy"));

    // Falls through to PATH.
    let p = resolve_gvproxy(
        |k| (k == "PATH").then(|| "/usr/local/bin:/bin".into()),
        None,
        |p| p == Path::new("/usr/local/bin/gvproxy"),
    );
    assert_eq!(p, PathBuf::from("/usr/local/bin/gvproxy"));

    // Bare name when nothing resolves (preserves a plain not-found failure).
    assert_eq!(
        resolve_gvproxy(|_| None, None, |_| false),
        PathBuf::from("gvproxy")
    );
}

#[test]
fn net_backend_selects_by_target_os() {
    let cfg = test_cfg();
    assert!(matches!(build_net_spec(&cfg, "linux"), NetSpec::Passt(_)));
    assert!(matches!(build_net_spec(&cfg, "macos"), NetSpec::Gvproxy(_)));
}
