use crate::common::{create_test_agent, pid_alive, test_pool, wait_for, wait_until, WAIT_DEADLINE};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use serde_json::json;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn empty_stdout_and_failed_polls_never_fire() {
    let timeout = WatcherConfig {
        interval_seconds: 60,
        timeout_seconds: 1,
        ..watcher_cfg("sleep 30")
    };
    for (why, cfg, errors, error_parts) in [
        ("empty stdout", watcher_cfg("true"), 0, &[][..]),
        (
            "non-zero exit",
            watcher_cfg("echo failure-output >&2; exit 7"),
            1,
            &["exit 7", "failure-output"][..],
        ),
        ("timeout", timeout, 1, &["timeout after"][..]),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "watcher-target", None).await;
        let now = chrono::Utc::now().timestamp();
        let id = make_watcher(&pool, &agent.id, &cfg, now).await;

        assert_eq!(WatcherRig::new().tick(&pool).await, 1, "{why}");
        let post = wait_for(&format!("{why}: watcher polled"), WAIT_DEADLINE, || async {
            let cfg = fetch_config(&pool, &id).await;
            cfg.last_polled_at.is_some().then_some(cfg)
        })
        .await;

        assert!(inbox(&pool, &agent.id).await.is_empty(), "{why}: no fire");
        let row = integration_row(&pool, &id).await;
        assert_eq!(row.last_fire_at, None, "{why}");
        assert!(
            row.next_fire_at.unwrap() >= now + 29,
            "{why}: timer advances"
        );
        assert_eq!(post.consecutive_errors, errors, "{why}");
        assert_eq!(post.last_errors.len(), errors as usize, "{why}");
        for part in error_parts {
            assert!(
                post.last_errors[0].contains(part),
                "{why}: {:?}",
                post.last_errors
            );
        }
    }
}

#[tokio::test]
async fn non_empty_stdout_fires_message_and_advances_last_fire_at() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        on_fire_message: "fired: {stdout}".into(),
        persistent: true,
        ..watcher_cfg("echo telegram-says-hi")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::new().tick(&pool).await;
    let inbox = wait_inbox(&pool, &agent.id, 1).await;

    assert_eq!(inbox.len(), 1);
    assert!(
        inbox[0].payload.contains("telegram-says-hi"),
        "{}",
        inbox[0].payload
    );
    assert!(
        inbox[0].payload.contains("[trigger:watcher:"),
        "{}",
        inbox[0].payload
    );
    assert!(integration_row(&pool, &id).await.last_fire_at.is_some());
    assert_eq!(fetch_config(&pool, &id).await.consecutive_errors, 0);
}

/// Continuous mode (interval 0) re-spawns on a later tick; chat-style
/// watchers (Telegram, Slack without MCP) depend on it.
#[tokio::test]
async fn continuous_mode_reissues_across_ticks() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        interval_seconds: 0,
        persistent: true,
        ..watcher_cfg("echo hi")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let rig = WatcherRig::new();

    assert_eq!(rig.tick(&pool).await, 1);
    wait_watcher(&pool, &id, |c| c.last_polled_at.is_some()).await;
    // A tick while the in-flight slot is still held spawns nothing.
    wait_until("continuous watcher re-spawns", WAIT_DEADLINE, || async {
        rig.tick(&pool).await == 1
    })
    .await;
    wait_inbox(&pool, &agent.id, 2).await;
}

#[tokio::test]
async fn overlapping_run_skipped_via_in_flight_set() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        interval_seconds: 0,
        ..watcher_cfg("sleep 0.5")
    };
    make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let rig = WatcherRig::new();

    assert_eq!(rig.tick(&pool).await, 1, "first tick spawns the poll");
    assert_eq!(rig.tick(&pool).await, 0, "second tick overlaps the first");
}

/// Cancelling a watcher group-kills its in-flight shell tree in shell and
/// http_poll modes, so a forked grandchild dies now, not at `timeout_seconds`.
#[cfg(unix)]
#[tokio::test]
async fn cancel_reaps_in_flight_subprocess_tree() {
    let missing = ["bash", "kill"].into_iter().find(|bin| {
        std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
    });
    if let Some(bin) = missing {
        eprintln!("skipping: {bin} unavailable on PATH");
        return;
    }
    allow_loopback_ssrf();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/bot.+/getUpdates$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":[]}"#))
        .mount(&server)
        .await;

    for http_poll in [false, true] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "cancel-target", None).await;
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        // Blocks in `wait`, so the poll stays in flight until cancelled.
        let hold = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let cfg = if http_poll {
            let owner = saturn::db::create_user(&pool, "owner").await.unwrap();
            let cred = seed_credential(&pool, &owner.id, "tg-token", "secret-token").await;
            let url = server.uri() + "/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=1";
            WatcherConfig {
                credential_refs: vec![cred_ref("MY_TOKEN", Some(&cred), "tg-token")],
                ..http_watcher(json!({
                    "request": {"url": url, "method": "GET"},
                    "post_process": hold,
                    "cursor": "0",
                }))
            }
        } else {
            watcher_cfg(hold)
        };
        let cfg = WatcherConfig {
            timeout_seconds: 120,
            ..cfg
        };
        let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
        let rig = WatcherRig::new();

        assert_eq!(rig.tick(&pool).await, 1, "http_poll={http_poll}");
        let label = format!("grandchild pidfile (http_poll={http_poll})");
        let pid: i32 = wait_for(&label, WAIT_DEADLINE, || async {
            std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok()
        })
        .await;
        assert!(pid_alive(pid), "http_poll={http_poll}: alive before cancel");

        rig.runtime.cancel(&id);
        let label = format!("grandchild reaped (http_poll={http_poll})");
        wait_until(&label, WAIT_DEADLINE, || async { !pid_alive(pid) }).await;
    }
}
