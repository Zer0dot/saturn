//! The process manager against stub children: start, crash, restart, stop.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use saturn_supervisor::canvas::{State, Supervisor, Table};
use saturn_supervisor::config::Config;
use saturn_supervisor::router::Client;

/// Stand-in for the image entrypoint: records its environment and pid under
/// its data root, leaves a grandchild in its group, and serves `/health`.
const RUNTIME: &str = r#"#!/bin/sh
mkdir -p "$SATURN_PATHS__DATA_ROOT/state"
env > "$SATURN_PATHS__DATA_ROOT/env"
sleep 600 &
echo $! > "$SATURN_PATHS__DATA_ROOT/grandchild"
echo $$ > "$SATURN_PATHS__DATA_ROOT/pid"
exec python3 -c '
import http.server, os
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200 if self.path == "/health" else 404); self.end_headers()
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", int(os.environ["SATURN_API__PORT"])), H).serve_forever()'
"#;

const VIZ: &str = r#"#!/bin/sh
echo $$ > "$(dirname "$VIZ_DB_PATH")/viz-pid"
exec python3 -c '
import os, socket, time
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
host, port = os.environ["VIZ_SERVER_BIND"].split(":"); s.bind((host, int(port))); s.listen()
time.sleep(600)'
"#;

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0); read its state instead.
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
    })
}

fn pid(path: PathBuf) -> i32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out: {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn free_port_base() -> u16 {
    // Six consecutive free ports for ordinals 1 and 2.
    loop {
        let base = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if base < 60000
            && (2..6).all(|n| std::net::TcpListener::bind(("127.0.0.1", base + n)).is_ok())
        {
            return base;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn canvases_start_restart_alone_and_leave_nothing_behind() {
    let dir = std::env::temp_dir().join(format!("supervisor-process-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("canvases")).unwrap();
    script(&dir.join("entrypoint.sh"), RUNTIME);
    script(&dir.join("viz"), VIZ);
    let store = dir.join("user.db");
    let config = Arc::new(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        store: store.clone(),
        canvas_base: dir.join("canvases"),
        port_base: free_port_base(),
        entrypoint: dir.join("entrypoint.sh"),
        viz: dir.join("viz"),
        skills: "/data/skills".into(),
    });
    // Values of the default canvas that must not leak into a child.
    std::env::set_var("SATURN_DATABASE__PATH", "/data/state/saturn.db");
    std::env::set_var(
        "SATURN_TOOLS__BASH__NAMESPACE_ROOT",
        "/data/agentroot/merged",
    );
    std::env::set_var("SATURN_CREDENTIALS__KEY", "shared-key");

    let table = Table::default();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let supervisor = Supervisor::new(config.clone(), table.clone(), Client::default());
    let running = tokio::spawn(supervisor.run(async {
        let _ = stopped.await;
    }));

    // No store, then a store with only the default canvas: nothing is spawned.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(table.read().unwrap().is_empty());
    let db = rusqlite::Connection::open(&store).unwrap();
    db.execute_batch(
        "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL UNIQUE);
         INSERT INTO canvases VALUES ('default', 0);",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(table.read().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.join("canvases")).unwrap().count(), 0);

    db.execute_batch("INSERT INTO canvases VALUES ('cx', 1), ('cy', 2)")
        .unwrap();
    let state = |id: &str| table.read().unwrap().get(id).map(|c| (c.state, c.restarts));
    until("both ready", || {
        state("cx") == Some((State::Ready, 0)) && state("cy") == Some((State::Ready, 0))
    })
    .await;

    let (x, y) = (dir.join("canvases/cx"), dir.join("canvases/cy"));
    let env = std::fs::read_to_string(x.join("env")).unwrap();
    let ports = table.read().unwrap()["cx"].clone();
    assert_eq!(
        (ports.api_port, ports.viz_port),
        (config.port_base + 2, config.port_base + 3)
    );
    for line in [
        "ROLE=runtime".to_string(),
        format!("SATURN_PATHS__DATA_ROOT={}", x.display()),
        "SATURN_PATHS__CANVAS_ID=cx".to_string(),
        format!("SATURN_PATHS__USER_STORE={}", store.display()),
        "SATURN_SKILLS__DIR=/data/skills".to_string(),
        "SATURN_API__HOST=127.0.0.1".to_string(),
        format!("SATURN_API__PORT={}", ports.api_port),
        "SATURN_API__PATH_PREFIX=/c/cx".to_string(),
        "SATURN_CREDENTIALS__KEY=shared-key".to_string(),
    ] {
        assert!(
            env.lines().any(|l| l == line),
            "{line} missing from child env"
        );
    }
    for name in [
        "SATURN_DATABASE__PATH=",
        "SATURN_TOOLS__BASH__",
        "HOME=",
        "VIZ_DB_PATH=",
    ] {
        assert!(
            !env.lines().any(|l| l.starts_with(name)),
            "{name} leaked into child env"
        );
    }

    // Kill X's runtime: X restarts with its viz, Y is never disturbed.
    let (x_pid, x_viz, x_grandchild) = (
        pid(x.join("pid")),
        pid(x.join("state/viz-pid")),
        pid(x.join("grandchild")),
    );
    let (y_pid, y_viz) = (pid(y.join("pid")), pid(y.join("state/viz-pid")));
    unsafe { libc::kill(x_pid, libc::SIGKILL) };
    until("x leaves ready", || {
        state("cx").is_some_and(|(s, _)| s != State::Ready)
    })
    .await;
    assert_eq!(state("cy"), Some((State::Ready, 0)));
    until("x ready again", || state("cx") == Some((State::Ready, 1))).await;
    assert!(
        !alive(x_pid) && !alive(x_viz) && !alive(x_grandchild),
        "old canvas processes survived the restart"
    );
    assert_ne!(pid(x.join("pid")), x_pid);
    assert_eq!(state("cy"), Some((State::Ready, 0)));
    assert!(alive(y_pid) && alive(y_viz) && pid(y.join("pid")) == y_pid);

    // A retired canvas stops both services and descendants, then waits for
    // already admitted proxy users to release all upstream handles.
    let y_grandchild = pid(y.join("grandchild"));
    let proxy = table.read().unwrap()["cy"]
        .forwarding
        .clone()
        .try_read_owned()
        .unwrap();
    db.execute_batch(
        "BEGIN;
         CREATE TABLE retired_canvases (id TEXT PRIMARY KEY, retired_at INTEGER NOT NULL,
           retired_by TEXT NOT NULL, quarantined_at INTEGER);
         DELETE FROM canvases WHERE id = 'cy';
         INSERT INTO retired_canvases VALUES ('cy', 1, 'owner', NULL);
         COMMIT;",
    )
    .unwrap();
    until("y removed", || state("cy").is_none()).await;
    assert!(!alive(y_pid) && !alive(y_viz) && !alive(y_grandchild));
    assert!(y.is_dir() && !quarantined(&db, "cy"));
    drop(proxy);
    if privileged_proc_scan() {
        until("y quarantined", || quarantined(&db, "cy")).await;
        assert!(!y.exists());
        let retired = dir.join("canvases/.retired");
        assert_eq!(
            retired.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(pid(retired.join("cy/pid")), y_pid);
    }
    assert_eq!(state("cx"), Some((State::Ready, 1)));

    // Shutdown leaves no process of any canvas group.
    let left = [
        pid(x.join("pid")),
        pid(x.join("state/viz-pid")),
        pid(x.join("grandchild")),
    ];
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), running)
        .await
        .expect("shutdown hung")
        .unwrap();
    assert!(
        left.iter().all(|pid| !alive(*pid)),
        "children outlived the supervisor"
    );
    assert!(table.read().unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

fn quarantined(db: &rusqlite::Connection, id: &str) -> bool {
    db.query_row(
        "SELECT quarantined_at IS NOT NULL FROM retired_canvases WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn privileged_proc_scan() -> bool {
    // The deployed scanner must fail closed if another process's identity
    // cannot be verified. Unprivileged CI still exercises real group stop,
    // controlled process inspection, and the filesystem crash windows.
    // SAFETY: geteuid takes no arguments.
    let privileged = unsafe { libc::geteuid() } == 0;
    if !privileged {
        eprintln!(
            "Skipping host-wide /proc ownership proof: requires privileged process inspection"
        );
    }
    privileged
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_recovers_retirement_intent_but_holds_unsafe_roots_and_live_orphans() {
    if !privileged_proc_scan() {
        return;
    }
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("supervisor-recover-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let base = dir.join("canvases");
    for id in ["aforeign", "blocked", "keep", "zed"] {
        std::fs::create_dir_all(base.join(id)).unwrap();
        std::fs::write(base.join(id).join("data"), id).unwrap();
    }
    symlink(base.join("keep"), base.join("bad-link")).unwrap();
    std::fs::set_permissions(base.join("blocked"), std::fs::Permissions::from_mode(0o777)).unwrap();
    let store = dir.join("user.db");
    let db = rusqlite::Connection::open(&store).unwrap();
    db.execute_batch(
        "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL UNIQUE);
         INSERT INTO canvases VALUES ('default', 0);
         CREATE TABLE retired_canvases (id TEXT PRIMARY KEY, retired_at INTEGER NOT NULL,
           retired_by TEXT NOT NULL, quarantined_at INTEGER);
         INSERT INTO retired_canvases VALUES ('aforeign', 1, 'owner', NULL),
           ('bad-link', 2, 'owner', NULL), ('blocked', 3, 'owner', NULL),
           ('unused', 4, 'owner', NULL), ('zed', 5, 'owner', NULL);",
    )
    .unwrap();
    let mut orphan = tokio::process::Command::new("sleep");
    orphan
        .arg("600")
        .env("SATURN_PATHS__DATA_ROOT", base.join("aforeign"))
        .kill_on_drop(true);
    let mut orphan = orphan.spawn().unwrap();
    let config = Arc::new(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        store,
        canvas_base: base.clone(),
        port_base: 3300,
        entrypoint: "/would-not-start".into(),
        viz: "/would-not-start".into(),
        skills: "/data/skills".into(),
    });
    let table = Table::default();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let supervisor = Supervisor::new(config, table.clone(), Client::default());
    let task = tokio::spawn(supervisor.run(async {
        let _ = stopped.await;
    }));
    until(
        "valid intent completes despite earlier blocked roots",
        || quarantined(&db, "zed"),
    )
    .await;
    assert!(table.read().unwrap().is_empty());
    assert!(quarantined(&db, "unused"));
    for id in ["aforeign", "bad-link", "blocked"] {
        assert!(!quarantined(&db, id));
        assert!(!base.join(".retired").join(id).exists());
    }
    assert!(orphan.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read_to_string(base.join("keep/data")).unwrap(),
        "keep"
    );
    assert_eq!(
        std::fs::read_to_string(base.join(".retired/zed/data")).unwrap(),
        "zed"
    );
    orphan.kill().await.unwrap();
    until("orphan no longer holds its retirement", || {
        quarantined(&db, "aforeign")
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(base.join(".retired/aforeign/data")).unwrap(),
        "aforeign"
    );
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(target_os = "linux")]
mod managed {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::process::{Child, Command};

    const WRITER: &str = r#"
python3 -c '
import os, time
os.setsid()
root = os.environ["SATURN_PATHS__DATA_ROOT"]
with open(root + "/canvas-data", "a") as data:
    data.write("generation\n"); data.flush()
    with open(root + "/detached.tmp", "w") as f: f.write(str(os.getpid()))
    os.rename(root + "/detached.tmp", root + "/detached")
    time.sleep(600)' &
"#;

    struct Pid(std::fs::File);

    impl Pid {
        fn new(pid: i32) -> Self {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
            Self(unsafe { std::fs::File::from_raw_fd(fd) })
        }

        fn signal(&self, signal: i32) {
            self.send(signal).unwrap();
        }

        fn send(&self, signal: i32) -> std::io::Result<()> {
            let result = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.0.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if result < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        fn exited(&self) -> bool {
            let mut fd = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut fd, 1, 0) == 1 }
        }
    }

    impl Drop for Pid {
        fn drop(&mut self) {
            let _ = self.send(libc::SIGKILL);
        }
    }

    struct Keeper(Child);

    impl Keeper {
        fn router(&self) -> Option<i32> {
            let keeper = self.0.id();
            std::fs::read_to_string(format!("/proc/{keeper}/task/{keeper}/children"))
                .ok()?
                .split_whitespace()
                .filter_map(|pid| pid.parse::<i32>().ok())
                .find(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .is_ok_and(|name| name.trim() == "saturn-supervis")
                })
        }
    }

    impl Drop for Keeper {
        fn drop(&mut self) {
            if self.0.try_wait().is_ok_and(|result| result.is_none()) {
                unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
                let _ = self.0.wait();
            }
        }
    }

    async fn status(port: u16, path: &str) -> Option<u16> {
        Client::default().status(port, path).await
    }

    async fn health(port: u16, id: &str, expected: u16) {
        let start = Instant::now();
        loop {
            if status(port, &format!("/c/{id}/health")).await == Some(expected) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out: {id} health {expected}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn managed_crash_drains_detached_writers_and_never_forges_a_lost_keeper_receipt() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("supervisor-keeper-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let base = dir.join("canvases");
        let store = dir.join("user.db");
        script(
            &dir.join("entrypoint.sh"),
            &RUNTIME
                .replace("sleep 600 &", &format!("sleep 600 &\n{WRITER}"))
                .replace(
                    "self.path == \"/health\"",
                    "self.path.endswith(\"/health\")",
                ),
        );
        script(&dir.join("viz"), VIZ);
        let db = rusqlite::Connection::open(&store).unwrap();
        db.execute_batch(
            "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER UNIQUE NOT NULL);
             INSERT INTO canvases VALUES ('default', 0), ('cx', 1), ('cy', 2);
             CREATE TABLE retired_canvases (id TEXT PRIMARY KEY, retired_at INTEGER NOT NULL,
                 retired_by TEXT NOT NULL, quarantined_at INTEGER);",
        )
        .unwrap();
        let api_ports = free_port_base();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(!(api_ports + 2..=api_ports + 5).contains(&port));
        let launch = || {
            Keeper(
                Command::new(env!("CARGO_BIN_EXE_saturn-supervisor"))
                    .args(["--managed"])
                    .env("SUPERVISOR_CANVAS_BASE", &base)
                    .env("SUPERVISOR_STORE", &store)
                    .env("SUPERVISOR_PORT_BASE", api_ports.to_string())
                    .env("SUPERVISOR_BIND", format!("127.0.0.1:{port}"))
                    .env("SUPERVISOR_ENTRYPOINT", dir.join("entrypoint.sh"))
                    .env("SUPERVISOR_VIZ", dir.join("viz"))
                    .spawn()
                    .unwrap(),
            )
        };
        let mut keeper = launch();
        health(port, "cx", 200).await;
        health(port, "cy", 200).await;
        let x = base.join("cx");
        let y = base.join("cy");
        until("both detached writers started", || {
            x.join("detached").exists() && y.join("detached").exists()
        })
        .await;
        let initial_writer_x = pid(x.join("detached"));
        let writer_x = Pid::new(initial_writer_x);
        let writer_y = Pid::new(pid(y.join("detached")));
        let retired_viz = Pid::new(pid(y.join("state/viz-pid")));
        let retired_runtime = Pid::new(pid(y.join("pid")));
        let first_router = keeper.router().unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("/proc/{}/comm", keeper.0.id()))
                .unwrap()
                .trim(),
            "saturn-keeper"
        );
        assert_ne!(unsafe { libc::getpgid(pid(y.join("detached"))) }, unsafe {
            libc::getpgid(pid(y.join("pid")))
        });

        let router = Pid::new(first_router);
        router.signal(libc::SIGSTOP);
        until("first router stopped", || {
            std::fs::read_to_string(format!("/proc/{first_router}/stat")).is_ok_and(|stat| {
                stat.rsplit(')')
                    .next()
                    .unwrap()
                    .trim_start()
                    .starts_with('T')
            })
        })
        .await;
        db.execute_batch(
            "BEGIN; DELETE FROM canvases WHERE id = 'cy';
             INSERT INTO retired_canvases VALUES ('cy', 1, 'owner', NULL); COMMIT;",
        )
        .unwrap();
        router.signal(libc::SIGKILL);
        health(port, "cy", 410).await;
        health(port, "cx", 200).await;
        let next_router = keeper.router().unwrap();
        assert_ne!(first_router, next_router);
        assert!(writer_x.exited() && writer_y.exited());
        assert!(retired_runtime.exited() && retired_viz.exited());
        until("replacement writer kept existing same-root data", || {
            std::fs::read_to_string(x.join("canvas-data"))
                .as_deref()
                .is_ok_and(|s| s == "generation\ngeneration\n")
                && pid(x.join("detached")) != initial_writer_x
        })
        .await;
        if privileged_proc_scan() {
            until("verified retirement quarantined", || quarantined(&db, "cy")).await;
            assert_eq!(
                std::fs::read_to_string(base.join(".retired/cy/canvas-data")).unwrap(),
                "generation\n"
            );
            assert!(!y.exists());
        }

        let new_writer = Pid::new(pid(x.join("detached")));
        let new_runtime = Pid::new(pid(x.join("pid")));
        let new_viz = Pid::new(pid(x.join("state/viz-pid")));
        let new_grandchild = Pid::new(pid(x.join("grandchild")));
        let new_router = Pid::new(next_router);
        let generation = std::fs::read(base.join(".supervisor/cx")).unwrap();
        let keeper_pid = Pid::new(keeper.0.id() as i32);
        keeper_pid.signal(libc::SIGKILL);
        keeper.0.wait().unwrap();
        until("router stops on keeper death", || new_router.exited()).await;
        assert!(!new_writer.exited());
        let replacement = launch();
        // Replacement can read retirement intent and bind the router, but
        // neither its different PID nor waiting can clear the unknown marker.
        health(port, "cy", 410).await;
        assert_eq!(status(port, "/c/cx/health").await, Some(503));
        assert_eq!(
            std::fs::read(base.join(".supervisor/cx")).unwrap(),
            generation
        );
        for writer in [new_writer, new_runtime, new_viz, new_grandchild] {
            if let Err(error) = writer.send(libc::SIGKILL) {
                assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
            }
            until("test writer stopped", || writer.exited()).await;
        }
        db.execute_batch(
            "BEGIN; DELETE FROM canvases WHERE id = 'cx';
             INSERT INTO retired_canvases VALUES ('cx', 2, 'owner', NULL); COMMIT;",
        )
        .unwrap();
        health(port, "cx", 410).await;
        drop(replacement);
        assert!(!quarantined(&db, "cx"));
        assert_eq!(
            std::fs::read(base.join(".supervisor/cx")).unwrap(),
            generation
        );
        assert!(x.join("canvas-data").exists());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
