use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
#[path = "deadlines/fixture.rs"]
mod fixture;
use fixture::{fake_server, Reply, Server};
async fn say(server: &Server) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let port: u16 = server.base.rsplit(':').next().unwrap().parse().unwrap();
    std::fs::write(
        dir.path().join("harness.json"),
        json!({
            "dir": dir.path(),
            "api_port": port,
            "mock_port": port,
            "saturn_pid": std::process::id(),
            "mock_pid": std::process::id(),
            "cookie": "test",
        })
        .to_string(),
    )
    .unwrap();
    let bin = env!("CARGO_BIN_EXE_saturnctl");
    let mut command = tokio::process::Command::new(bin);
    command
        .kill_on_drop(true)
        .args([
            "say",
            "live",
            "hello",
            "--timeout",
            "1",
            "--settle",
            "1",
            "--dir",
        ])
        .arg(dir.path());
    tokio::time::timeout(Duration::from_millis(1500), command.output())
        .await
        .expect("say exceeded its 1s quiet budget and scheduling allowance")
        .expect("running saturnctl")
}

#[tokio::test]
async fn say_timeout_never_fetches_an_unbounded_reporting_snapshot() {
    for have_snapshot in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let inboxes = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let posted = inboxes.clone();
        let server = fake_server(move |path| match path {
            "/api/v1/agents" => {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if n == 0 || (n == 1 && have_snapshot) {
                    Reply::json(r#"[{"id":"live","title":"Snapshot","status":"idle"}]"#)
                } else {
                    Reply::held_headers()
                }
            }
            "/api/v1/agents/live/inbox" => {
                if posted.fetch_add(1, Ordering::SeqCst) == 0 {
                    Reply::json("{}")
                } else {
                    Reply::stalled_body()
                }
            }
            _ => panic!("unexpected request {path}"),
        })
        .await;
        let out = say(&server).await;
        assert_eq!(out.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("TIMEOUT after 1s"), "{stdout}");
        if have_snapshot {
            assert!(stdout.contains("Snapshot"), "{stdout}");
        } else {
            assert!(stdout.contains("could not confirm quiet"), "{stdout}");
            assert!(stdout.contains("no agent state received"), "{stdout}");
            assert!(!stdout.contains("canvas still busy"), "{stdout}");
            assert!(!stdout.contains("no agents"), "{stdout}");
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            inboxes.load(Ordering::SeqCst),
            if have_snapshot { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn say_uses_the_settled_snapshot_for_rendering_and_errored_detection() {
    for errored in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let server = fake_server(move |path| match path {
            "/api/v1/agents" => {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    let status = if errored { "errored" } else { "idle" };
                    Reply::json(&format!(
                        r#"[{{"id":"live","title":"Settled","status":"{status}"}}]"#
                    ))
                } else {
                    Reply::held_headers()
                }
            }
            "/api/v1/agents/live/inbox" => Reply::json("[]"),
            _ => panic!("unexpected request {path}"),
        })
        .await;
        let out = say(&server).await;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let diagnostic = || {
            let clip =
                |bytes: &[u8]| String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).into_owned();
            format!(
                "errored={errored} exit={} reads={} stdout({})={:?} stderr({})={:?}",
                out.status,
                reads.load(Ordering::SeqCst),
                out.stdout.len(),
                clip(&out.stdout),
                out.stderr.len(),
                clip(&out.stderr),
            )
        };
        assert_eq!(
            out.status.code(),
            Some(if errored { 1 } else { 0 }),
            "{}",
            diagnostic(),
        );
        assert!(stdout.contains("Settled"), "{}", diagnostic());
        assert_eq!(stdout.contains("agent(s) errored"), errored, "{stdout}");
        assert!(!stdout.contains("TIMEOUT"), "{stdout}");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
}
