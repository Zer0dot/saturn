use super::*;

fn pm(bind: Ipv4Addr, host: u16, guest: u16) -> PortMap {
    PortMap { bind, host, guest }
}

#[test]
fn port_maps_and_codex_env_follow_bind_port_and_sign_in() {
    let lo = Ipv4Addr::LOCALHOST;
    let any = Ipv4Addr::UNSPECIFIED;
    let lan = Ipv4Addr::new(192, 168, 1, 10);
    let lo2 = Ipv4Addr::new(127, 0, 0, 2);
    // OpenAI's client registration pins the callback to localhost:1455.
    let codex = pm(lo, 1455, 1455);
    let cases = [
        (test_cfg(), vec![pm(lo, 9000, 8080), codex]),
        (
            Config {
                bind: any,
                ..test_cfg()
            },
            vec![pm(any, 9000, 8080), codex],
        ),
        // `bind` isn't persisted and later bare commands probe loopback, so
        // the loopback forward stays under any other `--bind`.
        (
            Config {
                bind: lan,
                ..test_cfg()
            },
            vec![pm(lo, 9000, 8080), pm(lan, 9000, 8080), codex],
        ),
        // 127.0.0.2 is loopback-range but not the address status probes.
        (
            Config {
                bind: lo2,
                ..test_cfg()
            },
            vec![pm(lo, 9000, 8080), pm(lo2, 9000, 8080), codex],
        ),
        // Duplicate host ports stop passt/gvproxy, so the app port wins and
        // the flag goes with the forward (a callback on Caddy hangs sign-in).
        (
            Config {
                port: 1455,
                ..test_cfg()
            },
            vec![pm(lo, 1455, 8080)],
        ),
        (
            Config {
                codex_oauth: false,
                ..test_cfg()
            },
            vec![pm(lo, 9000, 8080)],
        ),
    ];
    for (cfg, maps) in cases {
        let spec = linux_spec(&cfg);
        let env = env_of(&spec);
        assert_eq!(spec.port_maps, maps, "bind {} port {}", cfg.bind, cfg.port);
        assert_eq!(
            env.get("SATURN_SELFHOST__CODEX_OAUTH").map(String::as_str),
            maps.contains(&codex).then_some("true")
        );
        assert!(!env.contains_key("SATURN_SELFHOST__CLAUDE_OAUTH"));
    }
    assert!(bind_exposure_warning(lo2, 9000).is_none());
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
        spec.port_maps.contains(&pm(
            Ipv4Addr::LOCALHOST,
            CODEX_CALLBACK_PORT,
            CODEX_CALLBACK_PORT,
        )) && spec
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
    let spec = linux_spec(&test_cfg());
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
    let spec = fixed_spec(&test_cfg(), "macos");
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
        gv.token_file,
        PathBuf::from("/nonexistent/run/saturn-selfhost/gvproxy.token")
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
    let script = init_script(vec![]);
    assert!(
        script.contains("printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf; ")
    );
    assert!(!script.contains("192.168.127"));

    let mac = fixed_spec(&test_cfg(), "macos");
    let script = mac.entrypoint.last().unwrap();
    assert!(script.contains("nameserver 192.168.127.1"));
    assert!(!script.contains("172.16.0"));
}

#[test]
fn init_script_configures_netns_before_unmounting_boot_share() {
    let script = init_script(vec![]);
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
fn net_backend_selects_by_target_os() {
    let cfg = test_cfg();
    assert!(matches!(build_net_spec(&cfg, "linux"), NetSpec::Passt(_)));
    assert!(matches!(build_net_spec(&cfg, "macos"), NetSpec::Gvproxy(_)));
}
