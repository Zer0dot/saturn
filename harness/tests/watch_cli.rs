//! Runs the real `saturnctl watch` binary against a fake runtime.
//!
//! `verdict`'s unit tests cover the decision; this covers the loop that feeds
//! it. Without this, reverting the goal-before-deadline ordering, the
//! unknown-flag rejection and the unparseable-event bail all left the suite
//! green — the bugs' actual site was untested.

use std::io::Write;
use std::process::{Command, Output};

use axum::response::sse::{Event, Sse};
use axum::routing::get;
use axum::Router;
use futures::stream::{self, Stream, StreamExt};
use serde_json::json;

/// What the fake `/events` endpoint should do.
#[derive(Clone, Copy)]
enum Feed {
    /// Emit `n` events, then hold the connection open.
    Hold(usize),
    /// Emit `n` events, then close — what the runtime does on a lagging
    /// subscriber.
    Close(usize),
    /// Emit one frame the runtime failed to serialize.
    Unserializable,
}

async fn fake_runtime(feed: Feed, agents_ok: bool) -> u16 {
    let events = move || async move {
        let items: Vec<Result<Event, std::convert::Infallible>> = match feed {
            Feed::Hold(n) | Feed::Close(n) => (0..n)
                .map(|i| {
                    Ok(Event::default()
                        .event("agent.spawned")
                        .json_data(json!({ "id": format!("id-{i}"), "title": "T" }))
                        .unwrap())
                })
                .collect(),
            Feed::Unserializable => vec![Ok(Event::default().event("agent.spawned").data("error"))],
        };
        let s: std::pin::Pin<Box<dyn Stream<Item = _> + Send>> = match feed {
            // Never completing keeps the connection open, like a live runtime.
            Feed::Hold(_) => Box::pin(stream::iter(items).chain(stream::pending())),
            _ => Box::pin(stream::iter(items)),
        };
        Sse::new(s)
    };

    let agents = move || async move {
        if agents_ok {
            axum::Json(json!([])).into_response()
        } else {
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        }
    };
    use axum::response::IntoResponse;

    let app = Router::new()
        .route("/api/v1/events", get(events))
        .route("/api/v1/agents", get(agents));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    port
}

/// A state dir pointing `saturnctl` at the fake runtime. `saturn_pid` is this
/// test process so the liveness check passes.
fn state_dir(port: u16) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut f = std::fs::File::create(dir.path().join("harness.json")).unwrap();
    let state = json!({
        "dir": dir.path(),
        "api_port": port,
        "mock_port": port,
        "saturn_pid": std::process::id(),
        "mock_pid": std::process::id(),
        "cookie": "__Host-saturn_session=test",
    });
    write!(f, "{state}").unwrap();
    dir
}

fn watch(dir: &tempfile::TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_saturnctl"))
        .arg("watch")
        .args(args)
        .arg("--dir")
        .arg(dir.path())
        .output()
        .expect("running saturnctl")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_met_count_exits_zero_even_when_the_deadline_passes() {
    let dir = state_dir(fake_runtime(Feed::Hold(5), true).await);
    // The events arrive at once, so the goal and the deadline race; the goal
    // must win. Reversing the two checks makes this exit 1.
    let out = watch(&dir, &["-n", "3", "--timeout", "1"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unmet_count_exits_non_zero() {
    let dir = state_dir(fake_runtime(Feed::Hold(2), true).await);
    let out = watch(&dir, &["-n", "9", "--timeout", "2"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("2/9"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_deadline_exits_zero() {
    let dir = state_dir(fake_runtime(Feed::Hold(1), true).await);
    assert!(watch(&dir, &["--timeout", "1"]).status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_stream_exits_non_zero() {
    let dir = state_dir(fake_runtime(Feed::Close(2), true).await);
    let out = watch(&dir, &["--timeout", "5"]);
    assert!(
        !out.status.success(),
        "a truncated tail must not read as complete"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("events were missed"));
}

/// The runtime emits `data: error` when an event fails to serialize. A filter
/// must not hide it — that was a real hole once the filter short-circuited.
#[tokio::test(flavor = "multi_thread")]
async fn an_unserializable_event_fails_even_behind_a_filter() {
    for args in [
        vec!["--timeout", "5"],
        vec!["--timeout", "5", "--filter", "nothing-matches"],
    ] {
        let dir = state_dir(fake_runtime(Feed::Unserializable, true).await);
        let out = watch(&dir, &args);
        assert!(!out.status.success(), "args {args:?} must fail");
        assert!(String::from_utf8_lossy(&out.stderr).contains("incomplete"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_quiescence_poll_exits_non_zero() {
    let dir = state_dir(fake_runtime(Feed::Hold(2), false).await);
    let out = watch(&dir, &["--until", "quiet", "--timeout", "5"]);
    assert!(
        !out.status.success(),
        "a dead runtime is not a quiet canvas"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("500"));
}

/// A mistyped flag or a stray word must not read as a successful assertion.
#[tokio::test(flavor = "multi_thread")]
async fn junk_arguments_are_rejected_rather_than_ignored() {
    let dir = state_dir(fake_runtime(Feed::Hold(1), true).await);
    for args in [
        vec!["--untl", "quiet", "--timeout", "1"],
        vec!["quiet", "--timeout", "1"],
        vec!["--until", "loud", "--timeout", "1"],
        vec!["-n", "0", "--timeout", "1"],
        vec!["--timeout", "0"],
    ] {
        let out = watch(&dir, &args);
        assert!(!out.status.success(), "args {args:?} must be rejected");
    }
}

/// `-n <usize::MAX>` once collided with the "no goal" sentinel, so an unmet
/// goal exited 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_huge_count_is_still_a_goal() {
    let dir = state_dir(fake_runtime(Feed::Hold(1), true).await);
    let out = watch(&dir, &["-n", "18446744073709551615", "--timeout", "1"]);
    assert!(!out.status.success(), "an unmet goal must not exit 0");
}
