//! `create_inbound_webhook` storage, `ApiConfig::webhook_base`, and the public
//! `POST /webhooks/{token}` receiver, driven through the router (no LLM).

use crate::common::{create_test_agent, drain, test_app, test_app_with_events, test_pool, Api};
use crate::support::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use saturn::db::{self, Message};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;

/// A webhook with a fresh token, created by `creator` and attached to `attached`.
async fn seed_webhook(
    pool: &SqlitePool,
    creator: &str,
    attached: &[&str],
    context_prefix: Option<&str>,
) -> (String, String) {
    let token = format!("test_token_{}", uuid::Uuid::new_v4().simple());
    let cfg = json!({
        "kind": "webhook",
        "context_prefix": context_prefix,
        "url": format!("/webhooks/{token}"),
        "last_received_at": null,
    });
    let hook = seed_integration(pool, "webhook", "test_hook", &cfg, creator, attached).await;
    db::set_webhook_token(pool, &hook.id, &token).await.unwrap();
    (hook.id, token)
}

async fn post_hook(
    app: &Router,
    token: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> StatusCode {
    let mut request = Request::post(format!("/webhooks/{token}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    Api::anon(app)
        .send(request.body(body.into()).unwrap())
        .await
        .status
}

async fn trigger_message(pool: &SqlitePool, agent_id: &str) -> Message {
    inbox(pool, agent_id)
        .await
        .into_iter()
        .find(|m| m.payload.contains("[trigger:webhook:"))
        .expect("webhook trigger in inbox")
}

async fn last_received_at(pool: &SqlitePool, id: &str) -> Option<i64> {
    integration_row(pool, id).await.config["last_received_at"].as_i64()
}

#[test]
fn webhook_base_validates_external_base_url_and_falls_back_to_loopback() {
    let cases = [
        (
            "0.0.0.0",
            Some("https://saturn.example.com"),
            3000,
            Ok("https://saturn.example.com"),
        ),
        (
            "0.0.0.0",
            Some("https://saturn.example.com/"),
            3000,
            Ok("https://saturn.example.com"),
        ),
        (
            "0.0.0.0",
            Some("https://saturn.example.com:8443"),
            3000,
            Ok("https://saturn.example.com:8443"),
        ),
        ("127.0.0.1", None, 4242, Ok("http://localhost:4242")),
        ("0.0.0.0", None, 3000, Err(&["external_base_url"][..])),
        ("0.0.0.0", Some("   "), 3000, Err(&[][..])),
        (
            "0.0.0.0",
            Some("javascript:alert(1)"),
            3000,
            Err(&["http://", "https://"][..]),
        ),
        (
            "0.0.0.0",
            Some("data:text/html,<script>"),
            3000,
            Err(&[][..]),
        ),
        ("0.0.0.0", Some("saturn.example.com"), 3000, Err(&[][..])),
        (
            "0.0.0.0",
            Some("https://saturn.example.com/v1"),
            3000,
            Err(&["must not contain a path"][..]),
        ),
    ];
    for (host, external, port, expected) in cases {
        let cfg = saturn::config::ApiConfig {
            host: host.into(),
            port,
            external_base_url: external.map(Into::into),
            ..Default::default()
        };
        let got = cfg.webhook_base();
        match expected {
            Ok(base) => assert_eq!(got.as_deref(), Ok(base), "{host} {external:?}"),
            Err(parts) => {
                let error = got.expect_err(&format!("{host} {external:?} must be rejected"));
                for part in parts {
                    assert!(error.contains(part), "{external:?}: {error}");
                }
            }
        }
    }
}

#[tokio::test]
async fn webhook_db_round_trip_token_and_last_received() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "owner", None).await;
    let (id, token) = seed_webhook(&pool, &agent.id, &[], None).await;

    let found = db::get_webhook_integration_by_token(&pool, &token)
        .await
        .unwrap();
    assert_eq!(found.map(|i| i.id), Some(id.clone()), "findable by token");
    let missing = db::get_webhook_integration_by_token(&pool, "no-such-token").await;
    assert!(missing.unwrap().is_none());

    db::update_webhook_last_received(&pool, &id, 1_700_000_000)
        .await
        .unwrap();
    assert_eq!(last_received_at(&pool, &id).await, Some(1_700_000_000));
}

/// Token lookup is restricted to kind='webhook', so a token reused on another
/// row (only a partial unique index guards it) cannot fire from there.
#[tokio::test]
async fn webhook_lookup_kind_filter_excludes_non_webhook_rows() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "owner", None).await;
    let schedule = seed_integration(&pool, "schedule", "fake", &json!({}), &agent.id, &[]).await;
    let smuggle = "UPDATE integrations SET webhook_token = 'smuggled-token' WHERE id = ?";
    crate::common::exec(&pool, smuggle, &[&schedule.id]).await;

    let found = db::get_webhook_integration_by_token(&pool, "smuggled-token").await;
    assert!(found.unwrap().is_none());
}

#[tokio::test]
async fn receiver_valid_token_enqueues_message_and_updates_last_received() {
    let (app, pool) = test_app().await;
    let target = create_test_agent(&pool, "target", None).await;
    let (id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let headers = [
        ("content-type", "application/json"),
        ("user-agent", "stripe-test/1.0"),
    ];
    let status = post_hook(&app, &token, &headers, r#"{"event":"thing.happened"}"#).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let message = trigger_message(&pool, &target.id).await;
    assert!(matches!(message.sender, db::MessageSender::System));
    let payload = &message.payload;
    assert!(
        payload.contains(&format!("[trigger:webhook:{id}]")),
        "{payload}"
    );
    assert!(
        payload.contains("\"event\":\"thing.happened\""),
        "{payload}"
    );
    assert!(
        payload.contains("user-agent: stripe-test/1.0"),
        "kept for debugging"
    );
    assert!(
        last_received_at(&pool, &id).await.is_some(),
        "stamped on receipt"
    );
}

/// Unknown tokens answer 202 too, so the endpoint is no existence oracle.
#[tokio::test]
async fn receiver_unknown_token_returns_202_without_oracle_leak() {
    let (app, pool) = test_app().await;
    let target = create_test_agent(&pool, "target", None).await;

    let status = post_hook(&app, "totally-fictional-token", &[], "").await;

    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(inbox(&pool, &target.id).await.is_empty());
}

/// Credentials and internal `x-saturn-webhook-*` headers never reach the
/// agent, whatever their case; other headers do.
#[tokio::test]
async fn receiver_strips_authorization_cookie_and_internal_headers() {
    let lower = [
        ("authorization", "Bearer dont-leak-me-pls"),
        ("cookie", "session=secret-cookie-val"),
        ("x-saturn-webhook-signature", "internal-marker-do-not-echo"),
        ("x-custom-tag", "keep-me"),
    ];
    let mixed = [
        ("AUTHORIZATION", "Bearer DO-NOT-LEAK-UPPERCASE"),
        ("Cookie", "session=DO-NOT-LEAK-MIXED"),
        ("X-Saturn-Webhook-Internal", "DO-NOT-ECHO-MIXED"),
    ];
    for (headers, secrets, kept) in [
        (
            &lower[..],
            &[
                "dont-leak-me-pls",
                "secret-cookie-val",
                "internal-marker-do-not-echo",
            ][..],
            Some("x-custom-tag: keep-me"),
        ),
        (
            &mixed[..],
            &[
                "DO-NOT-LEAK-UPPERCASE",
                "DO-NOT-LEAK-MIXED",
                "DO-NOT-ECHO-MIXED",
            ][..],
            None,
        ),
    ] {
        let (app, pool) = test_app().await;
        let target = create_test_agent(&pool, "target", None).await;
        let (_, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

        let status = post_hook(&app, &token, headers, "payload").await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let payload = trigger_message(&pool, &target.id).await.payload;
        for secret in secrets {
            assert!(!payload.contains(secret), "{secret} leaked: {payload}");
        }
        if let Some(kept) = kept {
            assert!(payload.contains(kept), "{kept} missing: {payload}");
        }
    }
}

#[tokio::test]
async fn receiver_applies_context_prefix() {
    let (app, pool) = test_app().await;
    let target = create_test_agent(&pool, "target", None).await;
    let prefix = Some("Stripe production webhook");
    let (_, token) = seed_webhook(&pool, &target.id, &[&target.id], prefix).await;

    let status = post_hook(&app, &token, &[], "body content").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let payload = trigger_message(&pool, &target.id).await.payload;
    let prefix_at = payload.find("Stripe production webhook").expect("prefix");
    let body_at = payload.find("body content").unwrap();
    assert!(prefix_at < body_at, "context_prefix precedes the body");
}

#[tokio::test]
async fn receiver_fanouts_to_all_live_attached_skips_terminated() {
    let (app, pool) = test_app().await;
    let alice = create_test_agent(&pool, "alice", None).await;
    let bob = create_test_agent(&pool, "bob", None).await;
    let charlie = create_test_agent(&pool, "charlie", None).await;
    let attached = [alice.id.as_str(), bob.id.as_str(), charlie.id.as_str()];
    let (_, token) = seed_webhook(&pool, &alice.id, &attached, None).await;
    let (idle, terminated) = (db::AgentStatus::Idle, db::AgentStatus::Terminated);
    db::transition_agent_status(&pool, &charlie.id, idle, terminated)
        .await
        .unwrap();

    let status = post_hook(&app, &token, &[], "fanout").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    for (agent, live) in [(&alice, true), (&bob, true), (&charlie, false)] {
        let got = inbox(&pool, &agent.id).await;
        let received = got.iter().any(|m| m.payload.contains("fanout"));
        assert_eq!(received, live, "{}", agent.title);
    }
}

/// Events are emitted before the 202 returns, so a non-blocking drain is exact.
#[tokio::test]
async fn receiver_emits_trigger_fired_and_message_sent_events() {
    let (app, pool, events) = test_app_with_events().await;
    let target = create_test_agent(&pool, "target", None).await;
    let (id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;
    let mut rx = events.subscribe();

    let status = post_hook(&app, &token, &[], "payload-for-sse").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let events = drain(&mut rx);
    let fired = events.iter().find_map(|e| match e {
        SystemEvent::TriggerFired {
            integration_id,
            agent_id,
            kind,
            ..
        } => Some((integration_id.as_str(), agent_id.as_str(), kind.as_str())),
        _ => None,
    });
    assert_eq!(fired, Some((id.as_str(), target.id.as_str(), "webhook")));
    let sent = events
        .iter()
        .any(|e| matches!(e, SystemEvent::MessageSent { to, .. } if to == &target.id));
    assert!(sent, "MessageSent to the target");
}

/// With no live recipient the URL still counts as received, but no
/// `TriggerFired` goes out: consumers read it as "at least one agent saw this".
#[tokio::test]
async fn receiver_suppresses_trigger_fired_when_zero_live_recipients() {
    let (app, pool, events) = test_app_with_events().await;
    let target = create_test_agent(&pool, "doomed", None).await;
    let (id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;
    let (idle, terminated) = (db::AgentStatus::Idle, db::AgentStatus::Terminated);
    db::transition_agent_status(&pool, &target.id, idle, terminated)
        .await
        .unwrap();
    let mut rx = events.subscribe();

    let status = post_hook(&app, &token, &[], "nobody-listening").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // A late TriggerFired from a spawned task must land before the drain.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let fired = drain(&mut rx).into_iter().any(
        |e| matches!(e, SystemEvent::TriggerFired { integration_id, .. } if integration_id == id),
    );
    assert!(!fired, "no TriggerFired without a live recipient");
    assert!(last_received_at(&pool, &id).await.is_some());
}

#[tokio::test]
async fn receiver_rejects_oversize_body() {
    let (app, pool) = test_app().await;
    let target = create_test_agent(&pool, "target", None).await;
    let (_, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let status = post_hook(&app, &token, &[], vec![b'x'; 65 * 1024]).await;

    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "64 KB cap, before the handler"
    );
    assert!(inbox(&pool, &target.id).await.is_empty());
}

/// An explicit `(empty)` marker tells "fired with no body" from a null body.
#[tokio::test]
async fn receiver_handles_empty_body() {
    let (app, pool) = test_app().await;
    let target = create_test_agent(&pool, "target", None).await;
    let (_, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let status = post_hook(&app, &token, &[], Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let payload = trigger_message(&pool, &target.id).await.payload;
    assert!(payload.contains("Body:\n(empty)"), "{payload}");
}

/// A 70 KB body exceeds the webhook cap but not `/api/v1`'s 1 MB one, so a
/// 413 here would mean the webhook cap leaked onto the rest of the API.
#[tokio::test]
async fn webhook_body_cap_does_not_leak_to_api_v1() {
    let (app, _pool) = test_app().await;
    let body = json!({"display_name": "alice", "pad": "x".repeat(70 * 1024)});

    let reply = Api::anon(&app).post("/api/v1/login", body).await;

    assert_ne!(
        reply.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        reply.text
    );
}
