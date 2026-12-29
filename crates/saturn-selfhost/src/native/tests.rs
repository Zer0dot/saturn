use super::*;

fn scratch() -> PathBuf {
    let mut s = [0u8; 8];
    getrandom::fill(&mut s).unwrap();
    let dir = std::env::temp_dir().join(format!("selfhost-native-test-{}", hex::encode(s)));
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fake_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("bundle");
    for bin in ["saturn", "saturn-app-server", "caddy"] {
        script(&root.join("bin").join(bin), "exec sleep 600");
    }
    fs::create_dir_all(root.join("web")).unwrap();
    fs::write(root.join("web/index.html"), "<!doctype html>").unwrap();
    fs::write(
        root.join("saturn.native.toml"),
        "[api]\nhost = \"127.0.0.1\"\n",
    )
    .unwrap();
    root
}

fn cfg_at(dir: &Path) -> Config {
    Config::resolve(
        &dir.join("home"),
        &dir.join("config"),
        &dir.join("cache"),
        Some(&dir.join("run")),
        |_| None,
    )
    .unwrap()
}

fn secrets() -> Secrets {
    Secrets {
        session_secret: "s".repeat(64),
        credentials_key: "c".repeat(64),
        operator_token: "a".repeat(64),
    }
}

/// Run through `sh` so a parallel fork holding the fresh script open cannot
/// fail the exec with ETXTBSY.
fn launch(name: &'static str, script: &Path) -> Launch {
    Launch {
        name,
        program: PathBuf::from("/bin/sh"),
        args: vec![script.to_str().unwrap().to_string()],
        env: vec![],
        secrets: None,
    }
}

/// A plan running each named script from `dir`, with an empty log.
fn plan_in(dir: &Path, children: &[(&'static str, &Path)]) -> Plan {
    let plan = Plan {
        cwd: dir.to_path_buf(),
        log: dir.join("native.log"),
        children: children.iter().map(|&(n, s)| launch(n, s)).collect(),
    };
    fs::write(&plan.log, "").unwrap();
    plan
}

fn wait_for(path: &Path, want: usize) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let body = fs::read_to_string(path).unwrap_or_default();
        if body.lines().count() >= want || Instant::now() > deadline {
            return body;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mode_prefers_flag_then_env_then_persisted_then_install_shape() {
    use Mode::*;
    for (flag, env, persisted, vm_data, want) in [
        (None, None, None, false, (Native, Source::Default)),
        (None, None, None, true, (Vm, Source::Default)),
        (None, None, Some(Native), true, (Native, Source::Persisted)),
        (None, None, Some(Vm), false, (Vm, Source::Persisted)),
        (None, Some("native"), Some(Vm), true, (Native, Source::Env)),
        (None, Some("vm"), Some(Native), false, (Vm, Source::Env)),
        (Some(Vm), Some("native"), None, false, (Vm, Source::Flag)),
        (Some(Native), Some("vm"), None, true, (Native, Source::Flag)),
        (None, Some(""), None, false, (Native, Source::Default)),
    ] {
        let c = resolve_mode(flag, env, persisted, vm_data).unwrap();
        assert_eq!((c.mode, c.source), want, "{flag:?} {env:?} {persisted:?}");
    }
    let err = resolve_mode(None, Some("docker"), None, false).unwrap_err();
    assert!(err.to_string().contains("SATURN_MODE"), "{err}");
}

#[test]
fn env_chosen_modes_are_never_persisted() {
    let env = resolve_mode(None, Some("native"), None, false).unwrap();
    assert!(!env.persists());
    for c in [
        resolve_mode(Some(Mode::Vm), None, None, false).unwrap(),
        resolve_mode(None, None, None, false).unwrap(),
    ] {
        assert!(c.persists(), "{c:?}");
    }
}

#[test]
fn env_cannot_switch_an_existing_vm_install_to_native() {
    let env = resolve_mode(None, Some("native"), None, true).unwrap();
    let err = env.check_up().unwrap_err().to_string();
    assert!(err.contains("--native") && err.contains("--vm"), "{err}");
    let forced = resolve_mode(Some(Mode::Native), None, None, true).unwrap();
    assert!(forced.check_up().is_ok());
    let chosen_before = resolve_mode(None, None, Some(Mode::Native), true).unwrap();
    assert!(chosen_before.check_up().is_ok());
    let fresh = resolve_mode(None, Some("native"), None, false).unwrap();
    assert!(fresh.check_up().is_ok());
}

#[test]
fn persisted_mode_round_trips_and_ignores_garbage() {
    let dir = scratch();
    assert_eq!(persisted_mode(&dir), None);
    persist_mode(&dir, Mode::Vm).unwrap();
    assert_eq!(persisted_mode(&dir), Some(Mode::Vm));
    persist_mode(&dir, Mode::Native).unwrap();
    assert_eq!(persisted_mode(&dir), Some(Mode::Native));
    fs::write(dir.join(MODE_FILE), "bogus").unwrap();
    assert_eq!(persisted_mode(&dir), None);
}

#[test]
fn an_existing_vm_data_image_marks_the_install_as_vm() {
    for name in ["data.img", "data-locked.img"] {
        let dir = scratch();
        assert!(!has_vm_data(&dir));
        fs::write(dir.join(name), b"").unwrap();
        assert!(has_vm_data(&dir), "{name}");
    }
}

#[test]
fn native_config_defaults_overrides_and_rejects_bad_ports() {
    let ncfg = NativeConfig::resolve(|_| None).unwrap();
    assert_eq!(
        (ncfg.api_port, ncfg.viz_port, ncfg.bundle),
        (3000, 3100, None)
    );
    let ncfg = NativeConfig::resolve(|k| match k {
        "SATURN_NATIVE_API_PORT" => Some("4000".into()),
        "SATURN_NATIVE_VIZ_PORT" => Some("4100".into()),
        BUNDLE_ENV => Some("/opt/bundle".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!((ncfg.api_port, ncfg.viz_port), (4000, 4100));
    assert_eq!(ncfg.bundle, Some(PathBuf::from("/opt/bundle")));
    for bad in ["0", "70000", "x"] {
        let err = NativeConfig::resolve(|k| (k == "SATURN_NATIVE_API_PORT").then(|| bad.into()))
            .unwrap_err();
        assert!(err.to_string().contains("SATURN_NATIVE_API_PORT"), "{err}");
    }
    let ncfg = NativeConfig::resolve(|_| None).unwrap();
    assert!(ncfg.validate(8080).is_ok());
    assert!(ncfg.validate(3000).is_err());
    assert!(ncfg.validate(3100).is_err());
}

#[test]
fn bundle_validation_names_what_is_missing() {
    let dir = scratch();
    let err = Bundle::open(&dir.join("absent")).unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");

    let root = fake_bundle(&dir);
    assert_eq!(Bundle::open(&root).unwrap().root, root);

    fs::set_permissions(root.join("bin/caddy"), fs::Permissions::from_mode(0o644)).unwrap();
    let err = Bundle::open(&root).unwrap_err().to_string();
    assert!(err.contains("bin/caddy"), "{err}");
    fs::remove_file(root.join("bin/caddy")).unwrap();
    let err = Bundle::open(&root).unwrap_err().to_string();
    assert!(err.contains("bin/caddy"), "{err}");

    let root = fake_bundle(&scratch());
    fs::remove_file(root.join("web/index.html")).unwrap();
    let err = Bundle::open(&root).unwrap_err().to_string();
    assert!(err.contains("web/index.html"), "{err}");

    let root = fake_bundle(&scratch());
    fs::remove_file(root.join("saturn.native.toml")).unwrap();
    let err = Bundle::open(&root).unwrap_err().to_string();
    assert!(err.contains("saturn.native.toml"), "{err}");
}

#[test]
fn layout_lives_under_the_data_dir_with_private_state() {
    let dir = scratch();
    let layout = Layout::new(&dir.join("home-data"));
    assert_eq!(layout.root, dir.join("home-data/native"));
    assert_eq!(layout.bundles(), dir.join("home-data/native/bundle"));
    layout.create().unwrap();
    for sub in [
        "state",
        "uploads",
        "skills",
        "workspace/agents",
        "workspace/shared",
        "logs/runtime",
    ] {
        assert!(layout.root.join(sub).is_dir(), "{sub}");
    }
    for private in [layout.root.clone(), layout.state()] {
        let mode = fs::metadata(&private).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", private.display());
    }
}

#[test]
fn caddyfile_binds_loopback_and_routes_like_the_tenant() {
    let web = Path::new("/opt/saturn bundle/web");
    let file = caddyfile(8080, Ipv4Addr::LOCALHOST, 3000, 3100, 3200, web).unwrap();
    assert!(file.contains(":8080 {\n\tbind 127.0.0.1\n"), "{file}");
    assert!(file.contains("handle /health {\n\t\treverse_proxy 127.0.0.1:3000"));
    assert!(file.contains("handle /api/* {\n\t\treverse_proxy 127.0.0.1:3000"));
    assert!(file.contains("flush_interval -1"));
    assert!(file.contains("handle /api/v1/ws {\n\t\treverse_proxy 127.0.0.1:3100"));
    assert!(file.contains("root * \"/opt/saturn bundle/web\""));
    assert!(file.contains("try_files {path} /index.html"));
    assert!(file.contains("admin off"));
    assert!(
        file.contains(
            "http://*.localhost:8080 {\n\tbind 127.0.0.1\n\treverse_proxy 127.0.0.1:3000 {"
        ),
        "{file}"
    );

    let lan = Ipv4Addr::new(192, 168, 1, 5);
    let file = caddyfile(9000, lan, 3000, 3100, 3200, web).unwrap();
    assert!(file.contains("bind 127.0.0.1 192.168.1.5\n"), "{file}");
    let file = caddyfile(9000, Ipv4Addr::UNSPECIFIED, 3000, 3100, 3200, web).unwrap();
    assert!(file.contains("bind 0.0.0.0\n"), "{file}");

    for bad in ["/a\"b", "/a{path}", "/a\nb", "/a\\b"] {
        assert!(caddyfile(8080, Ipv4Addr::LOCALHOST, 3000, 3100, 3200, Path::new(bad)).is_err());
    }
}

#[test]
fn caddyfile_is_accepted_by_a_real_caddy() {
    let Some(caddy) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("caddy"))
        .find(|p| p.is_file())
    else {
        eprintln!("caddy not on PATH; skipping adapt check");
        return;
    };
    let dir = scratch();
    let path = dir.join("Caddyfile");
    let web = dir.join("web");
    fs::create_dir_all(&web).unwrap();
    let body = caddyfile(18080, Ipv4Addr::LOCALHOST, 13000, 13100, 13200, &web).unwrap();
    fs::write(&path, body).unwrap();
    let out = Command::new(caddy)
        .args(["adapt", "--adapter", "caddyfile", "--config"])
        .arg(&path)
        .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(json.contains("127.0.0.1:18080"), "{json}");
}

fn canned_upstream(reply: &'static str) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    port
}

fn get_via(port: u16, host: &str, path: &str) -> String {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn real_caddy_sends_every_app_host_path_to_saturn_only() {
    let Some(caddy) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("caddy"))
        .find(|p| p.is_file())
    else {
        eprintln!("caddy not on PATH; skipping routing check");
        return;
    };
    let dir = scratch();
    let web = dir.join("web");
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("index.html"), "spa").unwrap();
    let router = canned_upstream("router");
    let (api, viz) = (canned_upstream("api"), canned_upstream("viz"));
    // Below the ephemeral range, so no parallel test's port 0 bind can take it.
    let first = 10_000 + (std::process::id() % 10_000) as u16;
    let port = (first..)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .unwrap();
    let path = dir.join("Caddyfile");
    fs::write(
        &path,
        caddyfile(port, Ipv4Addr::LOCALHOST, api, viz, router, &web).unwrap(),
    )
    .unwrap();
    let mut child = Command::new(caddy)
        .args(["run", "--adapter", "caddyfile", "--config"])
        .arg(&path)
        .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
        .env("XDG_DATA_HOME", dir.join("xdg-data"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = (0..200).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    let app = format!("app-0b3c8f0e-7a6d-4e7b-9c1a-2f3e4d5c6b7a.localhost:{port}");
    let saturn = format!("localhost:{port}");
    let results = ready.then(|| {
        [
            (app.as_str(), "/", "api"),
            (app.as_str(), "/api/v1/ws", "api"),
            (app.as_str(), "/x.js", "api"),
            (saturn.as_str(), "/api/v1/ws", "viz"),
            (saturn.as_str(), "/api/v1/graph", "api"),
            (saturn.as_str(), "/", "spa"),
            (saturn.as_str(), "/c/work/", "spa"),
            (saturn.as_str(), "/c/work/health", "router"),
            (saturn.as_str(), "/c/work/api/v1/me", "router"),
            (saturn.as_str(), "/c/work/api/v1/ws", "router"),
            (saturn.as_str(), "/c/work/webhooks/token", "router"),
        ]
        .map(|(host, path, want)| (host, path, want, get_via(port, host, path)))
    });
    let _ = child.kill();
    let _ = child.wait();
    for (host, path, want, got) in results.expect("caddy did not start") {
        assert!(got.ends_with(want), "{host}{path}: {got}");
    }
}

#[test]
fn runtime_env_selects_native_without_isolation_keys() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    let layout = Layout::new(&cfg.data_dir);
    let ncfg = NativeConfig::resolve(|_| None).unwrap();
    let env = runtime_env(&cfg, &ncfg, &layout, &secrets_file(&cfg)).unwrap();
    let get = |k: &str| env.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    assert_eq!(get("SATURN_SELFHOST__NATIVE").as_deref(), Some("true"));
    for (key, value) in &env {
        for secret in ["s".repeat(64), "c".repeat(64), "a".repeat(64)] {
            assert!(
                !value.contains(&secret),
                "{key} leaks a secret into the environ"
            );
        }
    }
    assert_eq!(
        get("SATURN_SELFHOST__SECRETS_FILE"),
        Some(
            cfg.run_dir
                .join("native-secrets.env")
                .to_str()
                .unwrap()
                .into()
        )
    );
    assert_eq!(get("SATURN_API__HOST").as_deref(), Some("127.0.0.1"));
    assert_eq!(get("SATURN_API__PORT").as_deref(), Some("3000"));
    let root = layout.root.to_str().unwrap();
    assert_eq!(
        get("SATURN_DATABASE__PATH"),
        Some(format!("{root}/state/saturn.db"))
    );
    assert_eq!(
        get("SATURN_TOOLS__BASH__WORKING_DIR"),
        Some(format!("{root}/workspace"))
    );
    assert_eq!(get("SATURN_SELFHOST__CLAUDE_OAUTH"), None);
    assert_eq!(get("SATURN_SELFHOST__MANAGED_VM"), None);
    assert!(
        !env.iter()
            .any(|(k, _)| k.starts_with("SATURN_TOOLS__BASH__")
                && k != "SATURN_TOOLS__BASH__WORKING_DIR"),
        "{env:?}"
    );
    assert!(!env.iter().any(|(k, _)| k == "ROLE"));
}

#[test]
fn mounts_note_points_agents_at_host_paths() {
    let mut cfg = cfg_at(&scratch());
    cfg.mounts = vec![crate::runtime::Mount {
        host: PathBuf::from("/home/u/project"),
        guest: PathBuf::from("/data/workspace/project"),
        writable: true,
    }];
    let note = native_mounts_note(&cfg).unwrap();
    assert!(note.contains("/home/u/project (read-write)"), "{note}");
    assert!(!note.contains("/data/workspace"), "{note}");
}

#[test]
fn plan_runs_each_bundle_binary_from_the_native_root() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    let bundle = Bundle::open(&fake_bundle(&dir)).unwrap();
    let layout = Layout::new(&cfg.data_dir);
    let ncfg = NativeConfig::resolve(|_| None).unwrap();
    let plan = plan(&cfg, &ncfg, &bundle, &layout, &secrets()).unwrap();
    assert_eq!(plan.cwd, layout.root);
    let names: Vec<_> = plan.children.iter().map(|c| c.name).collect();
    assert_eq!(names, ["saturn-app-server", "caddy", "saturn"]);
    assert_eq!(plan.children[0].program, bundle.app_server());
    assert!(plan.children[0]
        .env
        .contains(&("VIZ_SERVER_BIND".into(), "127.0.0.1:3100".into())));
    let runtime = "http://127.0.0.1:3000/api/v1".to_string();
    assert!(plan.children[0]
        .env
        .contains(&("VIZ_RUNTIME_API".into(), runtime)));
    assert_eq!(plan.children[1].args[0], "run");
    assert_eq!(
        plan.children[1].args[2],
        layout.caddyfile().to_str().unwrap()
    );
    assert_eq!(plan.children[2].program, bundle.saturn());
}

#[test]
fn supervise_restarts_only_saturn_on_import_exit_then_stops_the_rest() {
    let dir = scratch();
    let runs = dir.join("runs");
    let viz_pid = dir.join("viz.pid");
    let saturn = dir.join("saturn.sh");
    script(
        &saturn,
        &format!(
            "echo run >> {runs}\n[ $(wc -l < {runs}) -ge 2 ] && exit 3\nexit 75",
            runs = runs.display()
        ),
    );
    let viz = dir.join("viz.sh");
    script(
        &viz,
        &format!("echo $$ >> {}\nexec sleep 600", viz_pid.display()),
    );
    let plan = plan_in(&dir, &[("saturn-app-server", &viz), ("saturn", &saturn)]);
    assert_eq!(supervise(&plan).unwrap(), 3);
    assert_eq!(fs::read_to_string(&runs).unwrap().lines().count(), 2);
    let viz_runs = wait_for(&viz_pid, 1);
    assert_eq!(viz_runs.lines().count(), 1, "app server is never restarted");
    let pid: i32 = viz_runs.trim().parse().unwrap();
    assert!(!crate::proc::is_alive(pid), "app server must be stopped");
}

#[test]
fn supervise_stops_the_stack_when_another_child_exits_75() {
    let dir = scratch();
    let saturn_pid = dir.join("saturn.pid");
    let saturn = dir.join("saturn.sh");
    script(
        &saturn,
        &format!("echo $$ > {}\nexec sleep 600", saturn_pid.display()),
    );
    let caddy = dir.join("caddy.sh");
    script(
        &caddy,
        &format!(
            "while [ ! -s {} ]; do sleep 0.05; done\nexit 75",
            saturn_pid.display()
        ),
    );
    let plan = plan_in(&dir, &[("caddy", &caddy), ("saturn", &saturn)]);
    assert_eq!(supervise(&plan).unwrap(), 75);
    let pid: i32 = wait_for(&saturn_pid, 1).trim().parse().unwrap();
    assert!(!crate::proc::is_alive(pid));
}

#[test]
fn children_get_only_launcher_chosen_saturn_env_and_run_in_the_root() {
    let dir = scratch();
    let out = dir.join("env.out");
    let program = dir.join("env.sh");
    script(
        &program,
        &format!("env > {o}\npwd >> {o}", o = out.display()),
    );
    let plan = plan_in(&dir, &[]);
    let mut child = launch("saturn", &program);
    child.env = vec![("SATURN_SELFHOST__NATIVE".into(), "true".into())];
    let inherited: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![
        ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
        ("SATURN_PORT".into(), "1".into()),
        ("SATURN_TOOLS__BASH__USER".into(), "agent".into()),
        ("VIZ_DB_PATH".into(), "/elsewhere".into()),
        ("KEEP_ME".into(), "yes".into()),
    ];
    let status = command(&plan, &child, &inherited)
        .unwrap()
        .status()
        .unwrap();
    assert!(status.success());
    let body = fs::read_to_string(&out).unwrap();
    assert!(body.contains("KEEP_ME=yes"), "{body}");
    assert_eq!(body.lines().last(), dir.to_str(), "{body}");
    let saturn_keys: Vec<_> = body
        .lines()
        .filter(|l| l.starts_with("SATURN_") || l.starts_with("VIZ_"))
        .collect();
    assert_eq!(saturn_keys, ["SATURN_SELFHOST__NATIVE=true"], "{body}");
}

#[test]
fn only_a_bare_finder_path_gains_the_users_tool_directories() {
    let finder = "/usr/bin:/bin:/usr/sbin:/sbin";
    let brew = "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin";
    let full = format!("{brew}:{finder}:/Users/a b/.local/bin:/Users/a b/.cargo/bin");
    for (path, home, want) in [
        (finder, "/Users/a b", full),
        (finder, "", format!("{brew}:{finder}")),
        (
            "/nix/bin:/usr/bin:/bin",
            "/Users/a b",
            "/nix/bin:/usr/bin:/bin".into(),
        ),
    ] {
        let mut env = vec![("HOME".into(), home.into()), ("PATH".into(), path.into())];
        extend_finder_path(&mut env);
        assert_eq!(env[1].1, *want);
        assert_eq!(env[0].1, home);
    }
}

#[test]
fn runtime_config_splices_protected_paths_and_owns_workspace() {
    let mounts = vec![crate::runtime::Mount {
        host: PathBuf::from("/home/u/my \"proj\"\\x"),
        guest: PathBuf::from("/data/workspace/x"),
        writable: true,
    }];
    let template = "[api]\nhost = \"127.0.0.1\"\n[tools]\nprotected_paths = [\"state\"]\n";
    let protected = [
        PathBuf::from("/h/.saturn/native/state"),
        PathBuf::from("/h/.config/saturn-selfhost"),
    ];
    let config = runtime_config(template, &mounts, &protected).unwrap();
    assert!(
        config.contains(
            "[tools]\nprotected_paths = [\"/h/.saturn/native/state\", \"/h/.config/saturn-selfhost\"]\n"
        ),
        "{config}"
    );
    assert!(!config.contains("[\"state\"]"), "{config}");
    assert!(
        config.contains("\n[workspace]\nenabled = true\n"),
        "{config}"
    );
    assert!(
        config.contains(r#"mount_dirs = ["/home/u/my \"proj\"\\x"]"#),
        "{config}"
    );
    let none = runtime_config(template, &[], &[]).unwrap();
    assert!(none.contains("mount_dirs = []"), "{none}");
    let err = runtime_config("[workspace]\nroot = \"/x\"\n", &[], &[]).unwrap_err();
    assert!(err.to_string().contains("[workspace]"), "{err}");
    let err = runtime_config("[api]\n", &[], &[]).unwrap_err();
    assert!(err.to_string().contains("protected_paths"), "{err}");
}

#[test]
fn protected_paths_cover_secrets_state_and_generated_config() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    let layout = Layout::new(&cfg.data_dir);
    let paths = protected_paths(&cfg, &layout);
    for want in [
        layout.state(),
        layout.config(),
        layout.logs(),
        layout.root.join("caddy"),
        layout.bundles(),
        cfg.data_dir.join("data.img"),
        cfg.data_dir.join("data-locked.img"),
        cfg.run_dir.clone(),
        cfg.secrets_file.parent().unwrap().to_path_buf(),
    ] {
        assert!(paths.contains(&want), "{want:?} not in {paths:?}");
    }
    for readable in [layout.workspace(), layout.uploads()] {
        assert!(
            !paths.iter().any(|p| readable.starts_with(p)),
            "{readable:?} must stay readable"
        );
    }
}

#[test]
fn spawn_hands_saturn_its_secrets_in_a_private_file() {
    let dir = scratch();
    let out = dir.join("seen");
    let program = dir.join("read.sh");
    script(&program, &format!("cat \"$1\" > {}", out.display()));
    let file = dir.join("run/native-secrets.env");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut child = launch("saturn", &program);
    child.args.push(file.to_str().unwrap().into());
    child.secrets = Some((file.clone(), secrets_body(&secrets())));
    let plan = plan_in(&dir, &[]);
    assert!(spawn(&plan, &child).unwrap().wait().unwrap().success());
    let seen = fs::read_to_string(&out).unwrap();
    assert!(seen.contains(&format!(
        "SATURN_SELFHOST__OPERATOR_TOKEN={}",
        "a".repeat(64)
    )));
    let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn supervise_stops_everything_when_saturn_crashes() {
    let dir = scratch();
    let viz_pid = dir.join("viz.pid");
    let viz = dir.join("viz.sh");
    script(
        &viz,
        &format!("echo $$ > {}\nexec sleep 600", viz_pid.display()),
    );
    let saturn = dir.join("saturn.sh");
    script(
        &saturn,
        &format!(
            "while [ ! -s {} ]; do sleep 0.05; done\nexit 1",
            viz_pid.display()
        ),
    );
    let plan = plan_in(&dir, &[("saturn-app-server", &viz), ("saturn", &saturn)]);
    assert_eq!(supervise(&plan).unwrap(), 1);
    let pid: i32 = wait_for(&viz_pid, 1).trim().parse().unwrap();
    assert!(
        !crate::proc::is_alive(pid),
        "a non-75 crash must stop the stack"
    );
}

/// A child that inherits the lock descriptor, like a forked stack process.
fn inheriting_child(lock: &fs::File, secs: &str) -> Child {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let fd = lock.as_raw_fd();
    let mut cmd = Command::new("sleep");
    cmd.arg(secs);
    // SAFETY: only fcntl between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().unwrap()
}

fn exited_pid() -> u32 {
    let mut gone = Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    gone.id()
}

#[test]
fn up_after_down_waits_out_an_exiting_inheritor() {
    let dir = scratch();
    let first = up_lock(&dir, || false, Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let spawned = Instant::now();
    let mut stack = inheriting_child(&first, "1");
    drop(first);
    fs::write(dir.join("launcher.lock"), format!("{} 0\n", exited_pid())).unwrap();
    let second = up_lock(&dir, || false, Duration::from_secs(10)).unwrap();
    let waited = spawned.elapsed();
    assert!(second.is_some(), "an exiting stack is not a starting `up`");
    assert!(
        waited >= Duration::from_secs(1),
        "lock taken before release"
    );
    stack.wait().unwrap();
    drop(second);
    assert!(up_lock(&dir, || false, Duration::from_secs(5))
        .unwrap()
        .is_some());
}

#[test]
fn up_lock_refuses_while_a_live_up_owns_it() {
    let dir = scratch();
    let lock = try_lock(&dir).unwrap().unwrap();
    let mut owner = inheriting_child(&lock, "30");
    drop(lock);
    let start = crate::proc::start_time(owner.id() as i32).unwrap_or(0);
    fs::write(
        dir.join("launcher.lock"),
        format!("{} {start}\n", owner.id()),
    )
    .unwrap();
    let started = Instant::now();
    let err = up_lock(&dir, || false, Duration::from_secs(10)).unwrap_err();
    assert!(err.to_string().contains("already starting"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!await_lock_release(&dir, Duration::from_secs(10)).unwrap());
    owner.kill().unwrap();
    owner.wait().unwrap();
}

#[test]
fn up_lock_yields_to_a_running_stack() {
    let dir = scratch();
    let lock = try_lock(&dir).unwrap().unwrap();
    let mut stack = inheriting_child(&lock, "30");
    drop(lock);
    assert!(up_lock(&dir, || true, Duration::from_secs(5))
        .unwrap()
        .is_none());
    stack.kill().unwrap();
    stack.wait().unwrap();
}

#[test]
fn down_waits_for_inheritors_and_names_stragglers() {
    let dir = scratch();
    let lock = try_lock(&dir).unwrap().unwrap();
    let mut stack = inheriting_child(&lock, "30");
    drop(lock);
    assert!(!await_lock_release(&dir, Duration::from_millis(300)).unwrap());
    #[cfg(target_os = "linux")]
    assert!(describe_holders(&dir).contains(&stack.id().to_string()));
    stack.kill().unwrap();
    stack.wait().unwrap();
    assert!(await_lock_release(&dir, Duration::from_secs(5)).unwrap());
}

#[test]
fn up_lock_is_exclusive_until_dropped() {
    let dir = scratch();
    let held = try_lock(&dir).unwrap();
    assert!(held.is_some());
    assert!(
        try_lock(&dir).unwrap().is_none(),
        "second holder must be refused"
    );
    drop(held);
    assert!(await_lock_release(&dir, Duration::from_secs(5)).unwrap());
}

#[test]
fn update_fetches_the_bundle_for_the_version_self_update_installed() {
    use crate::selfupdate::Outcome;
    let updated: Result<Outcome> = Ok(Outcome::Updated {
        from: "0.2.0".into(),
        to: "0.3.0".into(),
    });
    assert_eq!(update_target(&updated, "0.2.0").as_deref(), Some("0.3.0"));
    let current: Result<Outcome> = Ok(Outcome::UpToDate {
        version: "0.2.0".into(),
    });
    assert_eq!(update_target(&current, "0.2.0"), None);
    assert_eq!(
        update_target(&Err(anyhow::anyhow!("offline")), "0.2.0"),
        None
    );
}

#[test]
fn update_owns_the_bundle_dir_only_with_the_lock_and_no_live_stack() {
    assert!(update_exclusive(true, false).unwrap());
    assert!(!update_exclusive(true, true).unwrap());
    assert!(!update_exclusive(false, true).unwrap());
    let err = update_exclusive(false, false).unwrap_err().to_string();
    assert!(err.contains("starting"), "{err}");
}

#[test]
fn update_installs_the_new_launchers_bundle_else_its_own() {
    use bundles::Source;
    let env = Path::new("/b");
    assert_eq!(
        update_source(Some("0.3.0"), None, false, "0.2.0"),
        Source::Release("0.3.0".into())
    );
    assert_eq!(
        update_source(None, None, true, "0.2.0"),
        Source::Release("0.2.0".into())
    );
    assert_eq!(update_source(None, None, false, "0.2.0"), Source::Dev);
    assert_eq!(
        update_source(Some("0.3.0"), Some(env), true, "0.2.0"),
        Source::Env(env.to_path_buf())
    );
}

#[test]
fn update_refuses_while_another_up_holds_the_lock() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    let _held = try_lock(&cfg.run_dir).unwrap().unwrap();
    let owner = format!("{} 0\n", std::process::id());
    fs::write(cfg.run_dir.join("launcher.lock"), owner).unwrap();
    let err = update(&cfg).unwrap_err().to_string();
    assert!(err.contains("another `saturn up`"), "{err}");
}

#[test]
fn only_vm_state_enters_the_user_namespace() {
    let pick = |flag, vm_data| resolve_mode(flag, None, None, vm_data).unwrap();
    assert!(!needs_userns(Some(&pick(Some(Mode::Native), false))));
    assert!(!needs_userns(Some(&pick(None, false))));
    assert!(needs_userns(Some(&pick(Some(Mode::Native), true))));
    assert!(needs_userns(Some(&pick(Some(Mode::Vm), false))));
    assert!(needs_userns(None));
}

#[test]
fn native_canvas_launch_isolates_storage_and_shares_the_catalog_and_login() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    let layout = Layout::new(&cfg.data_dir);
    layout.create().unwrap();
    fs::write(layout.config(), "").unwrap();
    fs::write(layout.log_file(), "").unwrap();
    let bundle = Bundle::open(&fake_bundle(&dir)).unwrap();
    let ncfg = NativeConfig::resolve(|_| None).unwrap();
    let root = plan(&cfg, &ncfg, &bundle, &layout, &secrets()).unwrap();
    let env = |p: &Plan, i: usize| {
        command(p, &p.children[i], &[])
            .unwrap()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_str().unwrap().to_owned(),
                    v.unwrap().to_str().unwrap().to_owned(),
                )
            })
            .collect::<std::collections::HashMap<_, _>>()
    };
    let default = env(&root, 2);
    let first = canvases::child_plan(&root, "first", 3201, 3202).unwrap();
    let second = canvases::child_plan(&root, "second", 3203, 3204).unwrap();
    let a = env(&first, 0);
    let b = env(&second, 0);
    assert_eq!(a["SATURN_API__PATH_PREFIX"], "/c/first");
    assert_eq!(b["SATURN_PATHS__CANVAS_ID"], "second");
    assert_eq!(a["SATURN_API__PORT"], "3201");
    assert_eq!(env(&first, 1)["VIZ_SERVER_BIND"], "127.0.0.1:3202");
    assert_eq!(
        env(&first, 1)["VIZ_RUNTIME_API"],
        "http://127.0.0.1:3201/c/first/api/v1"
    );
    assert_eq!(
        env(&first, 1)["VIZ_DB_PATH"],
        a["SATURN_DATABASE__VIZ_PATH"]
    );
    assert_eq!(a["SATURN_PATHS__USER_STORE"], b["SATURN_PATHS__USER_STORE"]);
    assert_eq!(a["SATURN_SKILLS__DIR"], default["SATURN_SKILLS__DIR"]);
    for key in [
        "SATURN_DATABASE__PATH",
        "SATURN_DATABASE__VIZ_PATH",
        "SATURN_UPLOADS__DIR",
        "SATURN_WORKSPACE__ROOT",
        "SATURN_TOOLS__BASH__WORKING_DIR",
        "SATURN_LOGGING__DIR",
        "SATURN_SELFHOST__SECRETS_FILE",
    ] {
        assert_ne!(a[key], default[key]);
        assert_ne!(a[key], b[key]);
    }
    let restart = canvases::child_plan(&root, "first", 3211, 3212).unwrap();
    assert_eq!(
        env(&restart, 0)["SATURN_DATABASE__PATH"],
        a["SATURN_DATABASE__PATH"]
    );
    for invalid in ["default", "../escape", "/absolute", ""] {
        assert!(canvases::child_plan(&root, invalid, 3201, 3202).is_err());
    }
}

#[tokio::test]
async fn native_canvas_readiness_rejects_the_spa_fallback() {
    let client = saturn_supervisor::router::Client::default();
    assert!(
        !client
            .healthy(canned_upstream("<html>spa</html>"), "/c/work/health")
            .await
    );
    assert!(
        client
            .healthy(canned_upstream("ok"), "/c/work/health")
            .await
    );
}

#[test]
fn native_canvas_drains_agent_groups_and_recovers_orphans_without_stopping_siblings() {
    let dir = scratch();
    let cfg = cfg_at(&dir);
    fs::create_dir_all(&cfg.run_dir).unwrap();
    let mut sibling = Command::new("sleep");
    sibling.arg("60");
    let (mut other, other_record) = session::launch(sibling, &cfg.run_dir, "other").unwrap();
    let mut cmd = Command::new("python3");
    cmd.args([
        "-c",
        r#"
import os, subprocess
job = subprocess.Popen(['sleep','60'], preexec_fn=os.setpgrp, stdout=subprocess.DEVNULL)
print(job.pid)
"#,
    ])
    .stdout(Stdio::piped());
    let (mut leader, record) = session::launch(cmd, &cfg.run_dir, "test").unwrap();
    let mut line = String::new();
    std::io::Read::read_to_string(&mut leader.stdout.take().unwrap(), &mut line).unwrap();
    let job: i32 = line.trim().parse().unwrap();
    assert!(crate::proc::session_members(leader.id() as i32, 0).contains(&job));
    let started = crate::proc::start_time(job).unwrap();
    assert!(!crate::proc::session_members(leader.id() as i32, started + 1).contains(&job));
    session::drain(&leader, &record);
    leader.wait().unwrap();
    assert!(!record.exists());
    assert!(!crate::proc::session_members(leader.id() as i32, 0).contains(&job));
    assert!(other.try_wait().unwrap().is_none());
    assert!(orphans(&cfg).contains(&(other.id() as i32)));
    assert!(stop(&cfg).unwrap());
    other.wait().unwrap();
    assert!(!other_record.exists());
    assert!(orphans(&cfg).is_empty());
}
