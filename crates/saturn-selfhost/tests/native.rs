//! Native backend lifecycle against a fake bundle of shell scripts.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn scratch() -> PathBuf {
    let mut s = [0u8; 8];
    getrandom::fill(&mut s).unwrap();
    let dir = std::env::temp_dir().join(format!("selfhost-native-it-{}", hex::encode(s)));
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn alive(pid: i32) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, f)| f.split_whitespace().next().map(str::to_owned));
    if cfg!(target_os = "linux") {
        return state.is_some_and(|s| s != "Z" && s != "X");
    }
    // SAFETY: signal 0 only probes existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

struct Env {
    dir: PathBuf,
    out: PathBuf,
    home: PathBuf,
    port: u16,
    vars: Vec<(String, String)>,
}

impl Env {
    fn new() -> Env {
        Env::with_saturn(
            "echo $$ >> \"$FAKE_OUT/saturn.pids\"\n\
             cat \"$SATURN_SELFHOST__SECRETS_FILE\" > \"$FAKE_OUT/saturn.secrets\"\n\
             rm -f \"$SATURN_SELFHOST__SECRETS_FILE\"\n\
             env > \"$FAKE_OUT/saturn.env\"\n\
             pwd > \"$FAKE_OUT/saturn.cwd\"\n\
             [ \"$(wc -l < \"$FAKE_OUT/saturn.pids\")\" -eq 1 ] && exit 75\n\
             set -m\n\
             sleep 600 &\n\
             echo $! > \"$FAKE_OUT/agent.pid\"\n\
             exec sleep 600",
        )
    }

    fn with_saturn(saturn: &str) -> Env {
        let dir = scratch();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let bundle = dir.join("bundle");
        script(&bundle.join("bin/saturn"), saturn);
        script(
            &bundle.join("bin/saturn-app-server"),
            "echo $$ >> \"$FAKE_OUT/viz.pids\"\nexec sleep 600",
        );
        script(
            &bundle.join("bin/caddy"),
            "echo \"$@\" > \"$FAKE_OUT/caddy.args\"\n\
             echo $$ >> \"$FAKE_OUT/caddy.pids\"\nexec sleep 600",
        );
        fs::create_dir_all(bundle.join("web")).unwrap();
        fs::write(bundle.join("web/index.html"), "<!doctype html>").unwrap();
        fs::write(
            bundle.join("saturn.native.toml"),
            "[api]\n[tools]\nprotected_paths = []\n",
        )
        .unwrap();
        let home = dir.join("saturn-home");
        let port = free_port();
        let s = |p: &Path| p.to_str().unwrap().to_string();
        let vars = vec![
            ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
            ("HOME".into(), s(&dir.join("home"))),
            ("TMPDIR".into(), s(&dir)),
            ("XDG_CONFIG_HOME".into(), s(&dir.join("xdg-config"))),
            ("XDG_CACHE_HOME".into(), s(&dir.join("xdg-cache"))),
            ("XDG_DATA_HOME".into(), s(&dir.join("xdg-data"))),
            ("XDG_RUNTIME_DIR".into(), s(&dir.join("xdg-run"))),
            ("SATURN_HOME".into(), s(&home)),
            ("SATURN_PORT".into(), port.to_string()),
            ("SATURN_NATIVE_API_PORT".into(), free_port().to_string()),
            ("SATURN_NATIVE_VIZ_PORT".into(), free_port().to_string()),
            ("SATURN_NATIVE_BUNDLE".into(), s(&bundle)),
            ("SATURN_NO_OPEN".into(), "1".into()),
            ("SATURN_CODEX_OAUTH".into(), "0".into()),
            ("FAKE_OUT".into(), s(&out)),
        ];
        fs::create_dir_all(dir.join("xdg-run")).unwrap();
        fs::create_dir_all(dir.join("home")).unwrap();
        Env {
            dir,
            out,
            home,
            port,
            vars,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_saturn-selfhost"));
        cmd.args(args)
            .env_clear()
            .envs(self.vars.iter().map(|(k, v)| (k, v)));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn pid_file(&self) -> PathBuf {
        self.dir.join("xdg-run/saturn-selfhost/native.pid")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Answers `/health` on the app port, standing in for the fake caddy.
fn serve_health(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
}

#[test]
fn native_up_status_restart_and_down_own_the_whole_session() {
    let env = Env::new();
    let up = env
        .command(&["up"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("the supervisor pid file", || env.pid_file().is_file());
    serve_health(env.port);
    let up = up.wait_with_output().unwrap();
    assert!(
        up.status.success(),
        "{}\n{}",
        stdout(&up),
        String::from_utf8_lossy(&up.stderr)
    );
    assert!(stdout(&up).contains("up (native)"), "{}", stdout(&up));

    wait_until("saturn's import restart", || {
        pids(&env.out.join("saturn.pids")).len() == 2 && env.out.join("agent.pid").is_file()
    });
    assert_eq!(pids(&env.out.join("viz.pids")).len(), 1);
    assert_eq!(pids(&env.out.join("caddy.pids")).len(), 1);

    let saturn_env = fs::read_to_string(env.out.join("saturn.env")).unwrap();
    assert!(saturn_env.contains("SATURN_SELFHOST__NATIVE=true"));
    assert!(!saturn_env.contains("SATURN_NATIVE_BUNDLE="));
    assert!(!saturn_env.contains("SATURN_PORT="));
    let token = fs::read_to_string(env.dir.join("xdg-config/saturn-selfhost/secrets.env"))
        .unwrap()
        .lines()
        .find_map(|l| {
            l.strip_prefix("SATURN_SELFHOST__OPERATOR_TOKEN=")
                .map(str::to_owned)
        })
        .unwrap();
    assert!(
        !saturn_env.contains(&token),
        "secrets must not ride the environ"
    );
    let delivered = fs::read_to_string(env.out.join("saturn.secrets")).unwrap();
    assert!(delivered.contains(&format!("SATURN_SELFHOST__OPERATOR_TOKEN={token}")));
    assert!(!env
        .dir
        .join("xdg-run/saturn-selfhost/native-secrets.env")
        .exists());
    let native_toml = env.home.join("native/saturn.toml");
    assert_eq!(
        fs::metadata(&native_toml).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(fs::read_to_string(&native_toml)
        .unwrap()
        .contains("xdg-config/saturn-selfhost"));
    let native = env.home.join("native");
    assert_eq!(
        fs::read_to_string(env.out.join("saturn.cwd"))
            .unwrap()
            .trim(),
        native.to_str().unwrap()
    );
    let caddy_args = fs::read_to_string(env.out.join("caddy.args")).unwrap();
    let caddyfile = native.join("Caddyfile");
    assert_eq!(
        caddy_args.trim(),
        format!("run --config {} --adapter caddyfile", caddyfile.display())
    );
    assert!(fs::read_to_string(&caddyfile)
        .unwrap()
        .contains(&format!(":{} {{\n\tbind 127.0.0.1\n", env.port)));
    assert!(native.join("saturn.toml").is_file());
    assert_eq!(
        fs::read_to_string(env.home.join("launcher-mode")).unwrap(),
        "native"
    );
    assert!(env
        .dir
        .join("xdg-config/saturn-selfhost/secrets.env")
        .is_file());

    let status = stdout(&env.run(&["status"]));
    assert!(status.contains("mode     : native"), "{status}");
    assert!(status.contains("status   : running"), "{status}");
    assert!(status.contains("health   : healthy"), "{status}");

    let again = env.run(&["up"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("already running (native)"));

    let logs = stdout(&env.run(&["logs", "-n", "50"]));
    assert!(logs.contains("canvas-import restart"), "{logs}");

    let recorded = fs::read_to_string(env.pid_file()).unwrap();
    let supervisor: i32 = recorded.split_whitespace().next().unwrap().parse().unwrap();
    let mut stack = vec![supervisor];
    for name in ["saturn.pids", "viz.pids", "caddy.pids", "agent.pid"] {
        stack.extend(pids(&env.out.join(name)));
    }
    let down = env.run(&["down"]);
    assert!(down.status.success());
    assert_eq!(stdout(&down).trim(), "stopped.");
    for pid in &stack {
        assert!(!alive(*pid), "pid {pid} survived down");
    }
    assert!(!env.pid_file().exists());

    let status = stdout(&env.run(&["status"]));
    assert!(status.contains("status   : not running"), "{status}");
    assert_eq!(stdout(&env.run(&["down"])).trim(), "not running.");
}

#[test]
fn native_up_without_a_bundle_explains_how_to_get_one() {
    let env = Env::new();
    let mut cmd = env.command(&["up"]);
    cmd.env_remove("SATURN_NATIVE_BUNDLE");
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("SATURN_NATIVE_BUNDLE") && err.contains("--vm"),
        "{err}"
    );
    assert!(!env.pid_file().exists());
}

/// Starts `up` while the test answers health, the way the fake caddy can't.
fn boot(env: &Env) -> Output {
    let up = env
        .command(&["up"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("the supervisor pid file", || env.pid_file().is_file());
    serve_health(env.port);
    up.wait_with_output().unwrap()
}

fn recorded_supervisor(env: &Env) -> i32 {
    let recorded = fs::read_to_string(env.pid_file()).unwrap();
    recorded.split_whitespace().next().unwrap().parse().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn down_reaps_a_stack_whose_supervisor_was_killed() {
    let env = Env::new();
    assert!(boot(&env).status.success());
    wait_until("the restarted saturn", || {
        env.out.join("agent.pid").is_file()
    });
    let supervisor = recorded_supervisor(&env);
    // SAFETY: killing the supervisor this test started.
    unsafe { libc::kill(supervisor, libc::SIGKILL) };
    wait_until("the supervisor to die", || !alive(supervisor));
    let mut stack = pids(&env.out.join("viz.pids"));
    stack.extend(pids(&env.out.join("caddy.pids")));
    stack.extend(pids(&env.out.join("agent.pid")));
    stack.push(*pids(&env.out.join("saturn.pids")).last().unwrap());
    assert!(
        stack.iter().all(|p| alive(*p)),
        "children outlive a SIGKILLed supervisor"
    );

    let again = env.run(&["up"]);
    assert!(!again.status.success());
    assert!(
        stderr(&again).contains("without its supervisor"),
        "{}",
        stderr(&again)
    );

    let down = env.run(&["down"]);
    assert!(down.status.success(), "{}", stderr(&down));
    assert_eq!(stdout(&down).trim(), "stopped.");
    for pid in &stack {
        assert!(!alive(*pid), "orphan {pid} survived down");
    }
}

#[test]
fn up_refuses_while_another_up_holds_the_lock() {
    use std::os::fd::AsRawFd;
    let env = Env::new();
    let run_dir = env.dir.join("xdg-run/saturn-selfhost");
    fs::create_dir_all(&run_dir).unwrap();
    let lock = fs::File::create(run_dir.join("launcher.lock")).unwrap();
    // SAFETY: flock on a descriptor this test owns.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    fs::write(
        run_dir.join("launcher.lock"),
        format!("{} 0\n", std::process::id()),
    )
    .unwrap();
    let out = env.run(&["up"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("already starting"),
        "{}",
        stderr(&out)
    );
    assert!(!env.pid_file().exists());
}

#[test]
fn a_crashing_start_fails_fast_and_stops_the_stack() {
    let env = Env::with_saturn("exit 1");
    let started = Instant::now();
    let out = env.run(&["up"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("exited during startup"),
        "{}",
        stderr(&out)
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    for name in ["viz.pids", "caddy.pids"] {
        for pid in pids(&env.out.join(name)) {
            assert!(!alive(pid), "{name} {pid} survived a saturn crash");
        }
    }
    assert!(!env.pid_file().exists());
}

#[test]
fn env_forced_native_is_not_persisted_and_cannot_hijack_a_vm_install() {
    let env = Env::new();
    let mut up = env.command(&["up"]);
    up.env("SATURN_MODE", "native");
    let spawned = up
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("the supervisor pid file", || env.pid_file().is_file());
    serve_health(env.port);
    assert!(spawned.wait_with_output().unwrap().status.success());
    assert!(
        !env.home.join("launcher-mode").exists(),
        "env mode must not persist"
    );
    assert!(env.run(&["down"]).status.success());

    let vm = Env::new();
    fs::create_dir_all(&vm.home).unwrap();
    fs::write(vm.home.join("data.img"), b"").unwrap();
    let mut up = vm.command(&["up"]);
    up.env("SATURN_MODE", "native");
    let out = up.output().unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--native"), "{}", stderr(&out));
    assert!(!vm.pid_file().exists());
}

#[test]
fn garbage_mode_does_not_block_down() {
    let env = Env::new();
    let mut down = env.command(&["down"]);
    down.env("SATURN_MODE", "bogus");
    let out = down.output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let mut status = env.command(&["status"]);
    status.env("SATURN_MODE", "bogus");
    assert!(!status.output().unwrap().status.success());
}

#[test]
fn nuke_stops_the_native_stack_and_removes_its_state() {
    let env = Env::new();
    assert!(boot(&env).status.success());
    wait_until("the restarted saturn", || {
        env.out.join("agent.pid").is_file()
    });
    let mut stack = vec![recorded_supervisor(&env)];
    for name in ["saturn.pids", "viz.pids", "caddy.pids", "agent.pid"] {
        stack.extend(pids(&env.out.join(name)));
    }
    let out = env.run(&["nuke"]);
    assert!(out.status.success(), "{}", stderr(&out));
    for pid in &stack {
        assert!(!alive(*pid), "{pid} survived nuke");
    }
    assert!(!env.home.exists(), "nuke must remove native state");
    assert!(!env
        .dir
        .join("xdg-config/saturn-selfhost/secrets.env")
        .exists());
}

#[cfg(target_os = "linux")]
#[test]
fn packaged_relaunch_uses_live_port_and_private_window_pipe_unless_headless() {
    let env = Env::new();
    let launcher = env.dir.join("usr/bin/saturn-selfhost");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_saturn-selfhost"), &launcher).unwrap();
    script(
        &env.dir.join("usr/libexec/saturn-window"),
        r#"test "$#" = 1 && test "$1" = --window || exit 1
           read -r url || exit 1
           echo "$url" >> "$FAKE_OUT/window"
           echo READY"#,
    );
    let record = format!("{} 0 {}", std::process::id(), env.port);
    fs::create_dir_all(env.pid_file().parent().unwrap()).unwrap();
    fs::write(env.pid_file(), &record).unwrap();
    serve_health(env.port);
    let mut cmd = Command::new(launcher);
    cmd.env_clear()
        .envs(env.vars.iter().cloned())
        .env_remove("SATURN_PORT")
        .env("DISPLAY", ":1");
    let window = env.out.join("window");
    assert!(cmd.output().unwrap().status.success());
    cmd.env_remove("SATURN_NO_OPEN");
    assert!(!window.exists());
    for _ in 0..2 {
        let result = cmd.output().unwrap();
        assert!(result.status.success(), "{}", stderr(&result));
        assert!(!stdout(&result).contains("#operator="));
    }
    assert!(cmd.arg("--no-open").output().unwrap().status.success());
    let opens = fs::read_to_string(window).unwrap();
    assert_eq!(opens.lines().count(), 2);
    for url in opens.lines() {
        assert!(url.starts_with(&format!("http://localhost:{}#operator=", env.port)));
    }
    assert_eq!(fs::read_to_string(env.pid_file()).unwrap(), record);
}
