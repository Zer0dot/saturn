//! Runs the real `saturnctl watch` binary against a fake runtime.
//!
//! `verdict`'s unit tests cover the decision; this covers the loop that feeds
//! it. Without this, reverting the goal-before-deadline ordering, the
//! unknown-flag rejection and the unparseable-event bail all left the suite
//! green — the bugs' actual site was untested.

use std::io::Write;
use std::process::{Command, Output};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures::stream::{self, Stream, StreamExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// What the fake `/events` endpoint should do after its opening reset.
#[derive(Clone, Copy)]
enum Feed {
    /// Emit `n` events, then hold the connection open.
    Hold(usize),
    /// Emit `n` events, then close.
    Close(usize),
    /// Emit one event whose data is not JSON.
    Corrupt,
    /// Emit one event and a lag reset, then hold the connection open.
    Lagged,
    /// Emit a snapshot holding this live text, then hold.
    Snapshot(&'static str),
}

/// The bodies of the received `PUT /events/subscriptions` requests.
type Subscriptions = Arc<Mutex<Vec<Value>>>;

fn frame(name: &str, data: Value) -> Event {
    Event::default().event(name).json_data(data).unwrap()
}

fn reset(reason: &str) -> Event {
    let data = json!({"type": "stream_reset", "connection_id": "c-1", "reason": reason});
    frame("stream.reset", data)
}

fn spawned(i: usize) -> Event {
    let data = json!({ "id": format!("id-{i}"), "title": "T" });
    frame("agent.spawned", data)
}

/// Lists `a1`, `b2`, `omitted` and `refused`; the subscription route omits or
/// refuses the last two.
async fn subscribe(State(seen): State<Subscriptions>, Json(body): Json<Value>) -> Response {
    let mut ids = body["agent_ids"].as_array().unwrap().clone();
    seen.lock().unwrap().push(body);
    if ids.contains(&json!("refused")) {
        return (StatusCode::NOT_FOUND, "connection_not_found").into_response();
    }
    ids.retain(|id| id != "omitted");
    Json(json!({ "agent_ids": ids })).into_response()
}

async fn fake_runtime(feed: Feed, agents_ok: bool) -> u16 {
    fake_runtime_with(feed, agents_ok, Subscriptions::default()).await
}

async fn fake_runtime_with(feed: Feed, agents_ok: bool, seen: Subscriptions) -> u16 {
    let events = move || async move {
        let mut items = vec![reset("connected")];
        match feed {
            Feed::Hold(n) | Feed::Close(n) => items.extend((0..n).map(spawned)),
            Feed::Corrupt => items.push(Event::default().event("agent.spawned").data("error")),
            Feed::Lagged => items.extend([spawned(0), reset("lagged")]),
            Feed::Snapshot(text) => items.push(frame(
                "agent.stream_snapshot",
                json!({"agent_id": "a1", "content": text, "reasoning": ""}),
            )),
        }
        let items = stream::iter(items.into_iter().map(Ok::<_, std::convert::Infallible>));
        let s: std::pin::Pin<Box<dyn Stream<Item = _> + Send>> = match feed {
            Feed::Close(_) | Feed::Corrupt => Box::pin(items),
            // Never completing keeps the connection open, like a live runtime.
            _ => Box::pin(items.chain(stream::pending())),
        };
        Sse::new(s)
    };

    let agents = move || async move {
        if agents_ok {
            let row =
                |id: &str| json!({ "id": id, "title": format!("{id} title"), "status": "idle" });
            Json(json!(["a1", "b2", "omitted", "refused"].map(row))).into_response()
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        }
    };

    let app = Router::new()
        .route("/api/v1/events", get(events))
        .route("/api/v1/events/subscriptions", put(subscribe))
        .route("/api/v1/agents", get(agents))
        .with_state(seen);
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

/// A filter must not hide a corrupt event.
#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_event_fails_even_behind_a_filter() {
    for args in [
        vec!["--timeout", "5"],
        vec!["--timeout", "5", "--filter", "nothing-matches"],
    ] {
        let dir = state_dir(fake_runtime(Feed::Corrupt, true).await);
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

/// Neither the opening reset nor an empty snapshot is activity: counting one
/// would let `--until quiet` settle on a canvas that did nothing.
#[tokio::test(flavor = "multi_thread")]
async fn resets_and_empty_snapshots_neither_print_nor_arm_quiet() {
    for args in [vec!["--until", "quiet"], vec!["-n", "1"]] {
        let dir = state_dir(fake_runtime(Feed::Snapshot(""), true).await);
        let out = watch(&dir, &[args, vec!["--timeout", "2"]].concat());
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("timed out after 2s"));
        assert!(out.stdout.is_empty());
    }
    let dir = state_dir(fake_runtime(Feed::Snapshot("so far"), true).await);
    let out = watch(&dir, &["-n", "1", "--timeout", "5"]);
    assert!(out.status.success(), "live text is an event");
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("agent.stream_snapshot"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lagged_stream_exits_non_zero() {
    for (filter, printed) in [(".", 1), ("nothing-matches", 0)] {
        let dir = state_dir(fake_runtime(Feed::Lagged, true).await);
        let out = watch(&dir, &["--timeout", "5", "--filter", filter]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("events were missed"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).lines().count(),
            printed
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_subscribes_this_connection_and_fails_unless_every_agent_is_accepted() {
    let seen = Subscriptions::default();
    let dir = state_dir(fake_runtime_with(Feed::Hold(1), true, seen.clone()).await);
    let out = watch(&dir, &["-n", "1", "--timeout", "5"]);
    assert!(out.status.success());
    assert!(seen.lock().unwrap().is_empty(), "global events need no PUT");

    let out = watch(
        &dir,
        &["--agent", "a1,b2 title", "-n", "1", "--timeout", "5"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        *seen.lock().unwrap(),
        [json!({"connection_id": "c-1", "revision": 1, "agent_ids": ["a1", "b2"]})]
    );
    for (agent, why) in [
        ("a1,omitted", "did not subscribe agent omitted"),
        ("refused", "connection_not_found"),
        ("nobody", "no agent matching"),
        ("", "separated by commas"),
        ("a1,", "separated by commas"),
    ] {
        let out = watch(&dir, &["--agent", agent, "-n", "1", "--timeout", "5"]);
        assert!(!out.status.success(), "{agent}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(why), "{agent}: {stderr}");
    }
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
