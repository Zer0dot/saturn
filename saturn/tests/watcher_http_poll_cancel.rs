//! http_poll-mode cancellation coverage: cancelling a deleted watcher must
//! reap the `post_process` subprocess tree, not just abort the in-process
//! fetch. The shell-mode equivalent lives in `watcher_runtime.rs`; this proves
//! the same reap holds when the in-flight await is the http_poll post_process
//! `run_oneshot` (a different await topology — reqwest fetch, then shell).
//!
//! Own test binary because it sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF` (wiremock
//! binds to loopback, which the SSRF guard rejects by default). A separate
//! binary keeps that env var off the rejection tests and makes the single
//! `set_var` in this process sound.

mod common;

use saturn::api::integrations::{CredentialRef, HttpPollConfig, WatcherConfig, WatcherRequest};
use saturn::config::Config;
use saturn::db;
use saturn::tools::sandbox::SandboxPolicy;
use saturn::watcher::WatcherRuntime;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `kill -0 <pid>` exits 0 while the process exists, nonzero once it's gone.
fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_reaps_http_poll_post_process_subprocess() {
    // SAFETY: single test in this binary, so no parallel-test env race.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    for bin in ["bash", "kill"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: {} unavailable on PATH", bin);
            return;
        }
    }

    // Upstream getUpdates returns 200 so the in-process fetch succeeds and the
    // poll proceeds to the post_process stage.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/bot.+/getUpdates$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true,"result":[]}"#))
        .mount(&server)
        .await;

    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "tg-cancel", None).await;
    let key = common::test_credential_key();
    let owner = db::create_user(&pool, "owner").await.expect("create_user");
    let blob = saturn::credentials::encrypt(&key, "secret-token");
    let cred = db::create_credential(&pool, &owner.id, "tg-token", blob)
        .await
        .expect("create_credential");

    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("pp.pid");

    // post_process backgrounds a long-lived grandchild, records its pid, then
    // blocks in `wait` — so the poll stays in-flight at the post_process stage
    // (no fire, no self-timeout) until we cancel.
    let post_process = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let request_url = server.uri() + "/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=1";

    let cfg = WatcherConfig {
        poll_command: String::new(),
        interval_seconds: 30,
        on_fire_message: "{stdout}".into(),
        timeout_seconds: 120,
        description: None,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        credential_refs: vec![CredentialRef {
            name: "MY_TOKEN".into(),
            source_credential_id: Some(cred.id.clone()),
            source_credential_name: "tg-token".into(),
        }],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: Some(Box::new(HttpPollConfig {
            request: WatcherRequest {
                url: request_url,
                method: "GET".into(),
                headers: std::collections::HashMap::new(),
                body: None,
            },
            post_process,
            ack_request: None,
            cursor: Some("0".into()),
        })),
    };

    let config_str = serde_json::to_string(&cfg).unwrap();
    let integration = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "tg-cancel-test",
        &config_str,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &agent.id, &integration.id)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(now)
        .bind(&integration.id)
        .execute(&pool)
        .await
        .unwrap();

    let mut config = Config::default();
    config.workspace.enabled = false;
    let config = Arc::new(config);
    let sandbox = Arc::new(SandboxPolicy {
        enabled: false,
        allowed_roots: Vec::new(),
    });

    let runtime = WatcherRuntime::new();
    let (events_tx, _rx) = broadcast::channel(64);
    runtime
        .tick(&pool, &events_tx, &config, &sandbox, &key)
        .await
        .expect("tick");

    // Wait until post_process has actually started its subprocess.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if pidfile.exists()
            && !std::fs::read_to_string(&pidfile)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("post_process must record its grandchild pid")
        .trim()
        .parse()
        .expect("pid parses");
    assert!(
        pid_alive(pid),
        "post_process grandchild must be alive before cancel"
    );

    // Cancel — the delete-path action under test for http_poll mode.
    runtime.cancel(&integration.id);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && pid_alive(pid) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !pid_alive(pid),
        "post_process grandchild pid {} survived cancel — http_poll orphan leak",
        pid
    );
}
