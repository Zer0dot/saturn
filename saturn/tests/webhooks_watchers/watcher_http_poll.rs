//! End-to-end behavioral coverage of http_poll watcher mode.
//!
//! Proves the security property that motivates the mode: Saturn performs the
//! credentialed request in-process (the bot token reaches the upstream URL but
//! NEVER a subprocess argv or environ), pipes the response to the
//! non-credentialed `post_process` shell, fires into the agent inbox, persists
//! the cursor, and issues the credentialed ack — the token never leaving a
//! Rust stack frame into a subprocess.
//!
//! Own test binary because it sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF` (wiremock
//! binds to loopback, which the SSRF guard rejects by default). Isolating to a
//! separate binary keeps that env var from contaminating the rejection tests.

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

const TOKEN: &str = "secret-bot-token-1234567890";

#[tokio::test]
async fn http_poll_fetches_in_process_keeps_token_out_of_shell_and_fires() {
    // SAFETY: only test in this binary, so no parallel-test env race.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    // post_process needs bash + jq; skip on minimal hosts (same convention as
    // the catalog behavioral test).
    for bin in ["bash", "jq"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: {} not available on PATH", bin);
            return;
        }
    }

    // Upstream mock. The credential lands in the URL path, so matching on
    // `/bot.+/...` lets us later assert the token was substituted in-process.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/bot.+/getUpdates$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"ok":true,"result":[{"update_id":41,"message":{"message_id":7,"chat":{"id":777},"text":"hello"}}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/bot.+/setMessageReaction$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#))
        .mount(&server)
        .await;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "tg-target", None).await;

    // Credential, encrypted at rest under a non-system owner.
    let key = crate::common::test_credential_key();
    let owner = db::create_user(&pool, "owner").await.expect("create_user");
    let blob = saturn::credentials::encrypt(&key, TOKEN);
    let cred = db::create_credential(&pool, &owner.id, "tg-token", blob)
        .await
        .expect("create_credential");

    // post_process proves the leak fix: it tries to read the credential from
    // its OWN env under the ref's env-var name (`MY_TOKEN` — exactly what the
    // legacy shell mode would inject) and reports the result in the fire
    // payload. http_poll injects NO credential into the shell, so LEAK is empty.
    let post_process = r#"RESP=$(cat); \
LEAK=$(printenv MY_TOKEN 2>/dev/null || true); \
CID=$(printf '%s' "$RESP" | jq -r '.result[0].message.chat.id'); \
MID=$(printf '%s' "$RESP" | jq -r '.result[0].message.message_id'); \
U=$(printf '%s' "$RESP" | jq -r '.result[-1].update_id'); \
jq -cn --arg fire "from:$CID leak:[$LEAK]" --arg cursor "$((U + 1))" --argjson ack "[{\"chat_id\":$CID,\"message_id\":$MID}]" '{fire:$fire, cursor:$cursor, ack:$ack}'"#
        .to_string();

    let request_url = server.uri() + "/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=1";
    let ack_url = server.uri() + "/bot{{$credential}}/setMessageReaction";

    let cfg = WatcherConfig {
        poll_command: String::new(),
        interval_seconds: 30,
        on_fire_message: "{stdout}".into(),
        timeout_seconds: 5,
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
            ack_request: Some(WatcherRequest {
                url: ack_url,
                method: "POST".into(),
                headers: std::collections::HashMap::from([(
                    "Content-Type".to_string(),
                    "application/json".to_string(),
                )]),
                body: Some(r#"{"chat_id":{{chat_id}},"message_id":{{message_id}}}"#.into()),
            }),
            cursor: Some("0".into()),
        })),
    };

    // Insert + attach the watcher, due now.
    let config_str = serde_json::to_string(&cfg).unwrap();
    let integration = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "tg-test",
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

    // workspace disabled → post_process runs in the process cwd; no privilege
    // drop (runs as the current user).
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

    // Wait for the fire to land in the agent inbox.
    let mut payload: Option<String> = None;
    for _ in 0..250 {
        let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
        if let Some(m) = inbox.into_iter().next() {
            payload = Some(m.payload);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let payload = payload.expect("http_poll watcher must fire a message into the agent inbox");

    // Fired with the post_process `fire` payload (trigger prefix auto-prepended).
    assert!(
        payload.contains("from:777"),
        "fire payload must carry the post_process output; got: {}",
        payload
    );

    // LEAK FIX: the credential is not in the post_process env, so LEAK is empty,
    // and the token never appears anywhere in the fire payload.
    assert!(
        payload.contains("leak:[]"),
        "post_process must see NO credential in its env (leak fix); got: {}",
        payload
    );
    assert!(
        !payload.contains(TOKEN),
        "the bot token must never reach the fire payload; got: {}",
        payload
    );

    // In-process credentialing: the upstream received getUpdates with the token
    // in the URL path, and the credentialed ack POST.
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.iter().any(|r| {
            r.url.path().ends_with("/getUpdates") && r.url.path().contains(&format!("bot{}", TOKEN))
        }),
        "upstream must have received getUpdates with the credential substituted into the path \
         (in-process credentialing)"
    );
    assert!(
        reqs.iter()
            .any(|r| r.url.path().ends_with("/setMessageReaction")),
        "Saturn must issue the credentialed ack request"
    );

    // Cursor persisted: last update_id (41) + 1 = 42.
    let after: WatcherConfig = serde_json::from_value(
        db::get_integration(&pool, &integration.id)
            .await
            .unwrap()
            .unwrap()
            .config,
    )
    .unwrap();
    assert_eq!(
        after.http_poll.unwrap().cursor.as_deref(),
        Some("42"),
        "cursor must advance to the last update_id + 1"
    );
}
