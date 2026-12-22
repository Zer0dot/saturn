//! http_poll watcher mode: Saturn performs the credentialed request
//! in-process (the token never reaches subprocess argv or environ), pipes the
//! response to the uncredentialed `post_process` shell, fires, persists the
//! cursor and issues the credentialed ack.

use crate::common::{create_test_agent, test_pool, wait_for, WAIT_DEADLINE};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use serde_json::json;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "secret-bot-token-1234567890";

#[tokio::test]
async fn http_poll_fetches_in_process_keeps_token_out_of_shell_and_fires() {
    let missing = ["bash", "jq"].into_iter().find(|bin| {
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
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "tg-target", None).await;
    let owner = db::create_user(&pool, "owner").await.unwrap();
    let cred = seed_credential(&pool, &owner.id, "tg-token", TOKEN).await;

    // LEAK reports MY_TOKEN as shell mode would inject it; http_poll injects none.
    let post_process = r#"RESP=$(cat); \
LEAK=$(printenv MY_TOKEN 2>/dev/null || true); \
CID=$(printf '%s' "$RESP" | jq -r '.result[0].message.chat.id'); \
MID=$(printf '%s' "$RESP" | jq -r '.result[0].message.message_id'); \
U=$(printf '%s' "$RESP" | jq -r '.result[-1].update_id'); \
jq -cn --arg fire "from:$CID leak:[$LEAK]" --arg cursor "$((U + 1))" --argjson ack "[{\"chat_id\":$CID,\"message_id\":$MID}]" '{fire:$fire, cursor:$cursor, ack:$ack}'"#;
    let cfg = WatcherConfig {
        persistent: true,
        credential_refs: vec![cred_ref("MY_TOKEN", Some(&cred), "tg-token")],
        ..http_watcher(json!({
            "request": {
                "url": server.uri() + "/bot{{$credential}}/getUpdates?offset={{cursor}}&timeout=1",
                "method": "GET",
            },
            "post_process": post_process,
            "ack_request": {
                "url": server.uri() + "/bot{{$credential}}/setMessageReaction",
                "method": "POST",
                "headers": {"Content-Type": "application/json"},
                "body": r#"{"chat_id":{{chat_id}},"message_id":{{message_id}}}"#,
            },
            "cursor": "0",
        }))
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::new().tick(&pool).await;
    let payload = &wait_inbox(&pool, &agent.id, 1).await[0].payload;

    assert!(
        payload.contains("from:777"),
        "post_process output fires: {payload}"
    );
    assert!(
        payload.contains("leak:[]"),
        "no credential in post_process env: {payload}"
    );
    assert!(!payload.contains(TOKEN), "{payload}");
    let requests = server.received_requests().await.unwrap();
    let fetched = requests.iter().any(|r| {
        let path = r.url.path();
        path.ends_with("/getUpdates") && path.contains(&format!("bot{TOKEN}"))
    });
    assert!(fetched, "the fetch substitutes the credential in-process");
    let acked = requests
        .iter()
        .any(|r| r.url.path().ends_with("/setMessageReaction"));
    assert!(acked, "Saturn issues the credentialed ack");
    let cursor = fetch_config(&pool, &id).await.http_poll.unwrap().cursor;
    assert_eq!(cursor.as_deref(), Some("42"), "last update_id + 1");
}

#[tokio::test]
async fn http_poll_ephemeral_fire_spawns_fork_not_inbox_message() {
    allow_loopback_ssrf();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/feed$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"items":1}"#))
        .mount(&server)
        .await;
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "http-ephemeral-target", None).await;
    let cfg = http_watcher(json!({
        "request": {"url": server.uri() + "/feed", "method": "GET"},
        "post_process": r#"cat >/dev/null; printf '{"fire":"http-event-body"}'"#,
    }));
    make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::new().tick(&pool).await;
    let fork_id = wait_for("watcher fork", WAIT_DEADLINE, || async {
        forks_of(&pool, &agent.id).await.into_iter().next()
    })
    .await;
    let message = &wait_inbox(&pool, &fork_id, 1).await[0];

    assert_eq!(message.msg_type, db::MessageType::CallbackRequest);
    assert!(
        message.payload.contains("http-event-body"),
        "{}",
        message.payload
    );
    assert!(
        message.payload.contains("[trigger:watcher:"),
        "{}",
        message.payload
    );
    assert!(
        inbox(&pool, &agent.id).await.is_empty(),
        "target inbox untouched"
    );
}
