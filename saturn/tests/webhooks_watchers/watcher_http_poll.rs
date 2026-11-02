//! End-to-end coverage of http_poll watcher mode: Saturn performs the
//! credentialed request in-process (token never reaches subprocess argv/environ),
//! pipes the response to the non-credentialed `post_process` shell, fires into
//! the agent inbox, persists the cursor, and issues the credentialed ack. Own
//! test binary: sets `SATURN_TEST_ALLOW_LOOPBACK_SSRF` (wiremock binds loopback)
//! without contaminating the SSRF-rejection tests in other binaries.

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
    // post_process needs bash + jq; skip on minimal hosts.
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

    // URL-embedded credential; regex matches path for the substitution check.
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

    // post_process reads its own env for MY_TOKEN (what legacy shell mode would
    // inject) and reports it; http_poll injects none, so LEAK must be empty.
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
        persistent: true,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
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

    // workspace disabled: post_process runs as current user, no privilege drop.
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
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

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

    // Credential absent from post_process env; must never reach the fire payload.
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

    // In-process credentialing: upstream saw the token in URL, plus ack POST.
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

#[tokio::test]
async fn http_poll_ephemeral_fire_spawns_fork_not_inbox_message() {
    // SAFETY: env var shared only within this test binary's SSRF-allow tests.
    unsafe {
        std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/feed$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"items":1}"#))
        .mount(&server)
        .await;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "http-ephemeral-target", None).await;

    let cfg = WatcherConfig {
        poll_command: String::new(),
        interval_seconds: 30,
        on_fire_message: "{stdout}".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: Some(Box::new(HttpPollConfig {
            request: WatcherRequest {
                url: server.uri() + "/feed",
                method: "GET".into(),
                headers: std::collections::HashMap::new(),
                body: None,
            },
            // No shell deps: swallow stdin, emit the fire object directly.
            post_process: r#"cat >/dev/null; printf '{"fire":"http-event-body"}'"#.into(),
            ack_request: None,
            cursor: None,
        })),
    };
    let config_str = serde_json::to_string(&cfg).unwrap();
    let integration = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        "http-ephemeral",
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
    sqlx::query("UPDATE integrations SET next_fire_at = ? WHERE id = ?")
        .bind(chrono::Utc::now().timestamp())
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
        .tick(
            &pool,
            &events_tx,
            &config,
            &sandbox,
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    // Fork setup writes its trigger message last — wait on the fork inbox.
    let mut fork_payload: Option<(String, db::Message)> = None;
    for _ in 0..250 {
        if let Some(fork_id) =
            sqlx::query_scalar::<_, String>("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
                .bind(&agent.id)
                .fetch_optional(&pool)
                .await
                .unwrap()
        {
            let inbox = db::get_agent_inbox(&pool, &fork_id, true).await.unwrap();
            if let Some(m) = inbox.into_iter().next() {
                fork_payload = Some((fork_id, m));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_fork_id, msg) =
        fork_payload.expect("ephemeral http_poll fire must spawn a fork with a trigger message");
    assert_eq!(msg.msg_type, db::MessageType::CallbackRequest);
    assert!(
        msg.payload.contains("http-event-body"),
        "fork payload must carry the post_process fire body; got: {}",
        msg.payload
    );
    assert!(
        msg.payload.contains("[trigger:watcher:"),
        "fork payload must carry trigger framing; got: {}",
        msg.payload
    );

    let target_inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(
        target_inbox.is_empty(),
        "ephemeral http_poll fire must not enqueue into the target's inbox"
    );
}
