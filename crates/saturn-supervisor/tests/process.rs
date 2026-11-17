//! The process manager against stub children: start, crash, restart, stop.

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
    use std::os::unix::fs::PermissionsExt;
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

    // A canvas removed from the registry is stopped; the other stays.
    db.execute_batch("DELETE FROM canvases WHERE id = 'cy'")
        .unwrap();
    until("y removed", || state("cy").is_none()).await;
    assert!(!alive(y_pid) && !alive(y_viz) && !alive(pid(y.join("grandchild"))));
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
