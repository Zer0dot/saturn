use super::*;

#[test]
fn spec_carries_the_tenant_env_contract() {
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();

    assert_eq!(env["ROLE"], "tenant");
    // runuser lives in /usr/sbin; without PATH the guest bash tool can't
    // resolve it and every command ENOENTs.
    assert_eq!(
        env["PATH"],
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    );
    assert_eq!(env["SATURN_SESSION__SECRET"], "aa".repeat(32));
    assert_eq!(env["SATURN_CREDENTIALS__KEY"], "bb".repeat(32));
    // DBs must live in the root-only /data/state dir, not the volume root —
    // that 0700 dir is what keeps the agent user from reading them.
    assert_eq!(env["SATURN_DATABASE__PATH"], "/data/state/saturn.db");
    assert_eq!(env["VIZ_DB_PATH"], "/data/state/viz.db");
    // Uploads + workspace stay agent-owned under the volume root.
    assert_eq!(env["SATURN_UPLOADS__DIR"], "/data/uploads");
    // Skills on the volume — a rootfs-relative dir is wiped on image update.
    assert_eq!(env["SATURN_SKILLS__DIR"], "/data/skills");
    assert_eq!(env["SATURN_WORKSPACE__ROOT"], "/data/workspace");
    // Bash tool cwd is part of the reference-launcher env contract — keep it.
    assert_eq!(env["SATURN_TOOLS__BASH__WORKING_DIR"], "/data/workspace");
    // Durable runtime logs on the persistent volume, root-only dir.
    assert_eq!(env["SATURN_LOGGING__DIR"], "/data/state/logs");
    // RUST_LOG rides along only when the host sets it.
    assert!(!env.contains_key("RUST_LOG"));
}

#[test]
fn configured_public_url_uses_the_sealed_core_boot_carrier_only() {
    for target in ["linux", "macos"] {
        let plain = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), target);
        assert!(!plain
            .env
            .iter()
            .any(|(key, _)| key == "SATURN_API__EXTERNAL_BASE_URL"));
        let cfg = Config {
            external_base_url: Some("https://saturn.example.com".into()),
            ..test_cfg()
        };
        let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), target);
        assert_eq!(
            spec.env
                .iter()
                .filter(|(key, _)| key == "SATURN_API__EXTERNAL_BASE_URL")
                .count(),
            1
        );
        assert!(spec
            .env
            .iter()
            .any(|(key, value)| key == "SATURN_API__EXTERNAL_BASE_URL"
                && value == "https://saturn.example.com"));
        let rendered = crate::bootenv::render_env_file(&spec.env).unwrap();
        assert!(
            rendered.contains("export SATURN_API__EXTERNAL_BASE_URL=https://saturn.example.com\n")
        );
        assert!(spec
            .entrypoint
            .iter()
            .all(|arg| !arg.contains("saturn.example.com")));
        assert_eq!(cfg.app_url(), "http://localhost:9000");
    }
}

#[test]
fn spec_forwards_host_rust_log_when_set() {
    let cfg = Config {
        rust_log: Some("saturn=trace".into()),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["RUST_LOG"], "saturn=trace");
}

#[test]
fn spec_injects_agent_cap_only_when_set() {
    // Unset: neither limits var — the image default stays in force.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert!(!spec.env.iter().any(|(k, _)| k.starts_with("SATURN_LIMITS")));

    let capped = Config {
        cap: Some(20),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&capped, &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["SATURN_LIMITS__MAX_PERSISTENT_AGENTS"], "20");
    assert!(!env.contains_key("SATURN_LIMITS__ENABLED"));

    // 0 = uncapped: enforcement off entirely, no count override.
    let uncapped = Config {
        cap: Some(0),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&uncapped, &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["SATURN_LIMITS__ENABLED"], "false");
    assert!(!env.contains_key("SATURN_LIMITS__MAX_PERSISTENT_AGENTS"));
}

#[test]
fn spec_injects_tool_rounds_only_when_set() {
    // Unset: no override — the image default stays in force.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert!(!spec
        .env
        .iter()
        .any(|(k, _)| k == "SATURN_TOOLS__MAX_TOOL_ROUNDS"));

    let cfg = Config {
        tool_rounds: Some(250),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["SATURN_TOOLS__MAX_TOOL_ROUNDS"], "250");
}

#[test]
fn spec_injects_max_concurrent_only_when_set() {
    // Unset: no override — the image default stays in force.
    let spec = build_vm_spec_for(&test_cfg(), &fixed_secrets(), Path::new("/rootfs"), "linux");
    assert!(!spec
        .env
        .iter()
        .any(|(k, _)| k == "SATURN_DISPATCHER__MAX_CONCURRENT"));

    let cfg = Config {
        max_concurrent: Some(10),
        ..test_cfg()
    };
    let spec = build_vm_spec_for(&cfg, &fixed_secrets(), Path::new("/rootfs"), "linux");
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["SATURN_DISPATCHER__MAX_CONCURRENT"], "10");
}
