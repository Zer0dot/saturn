//! Tests for Stream 4c — `create_inbound_webhook` agent tool + the public
//! `POST /webhooks/{token}` receiver path.
//!
//! Mirrors the Stream 4b layout: light-touch tool registration + description
//! checks, then the meat of the behaviour exercised against the receiver via
//! `oneshot()` (no LLM in the loop, just HTTP + DB observable state).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use saturn::db;
use saturn::events::SystemEvent;
use tower::ServiceExt;

// =============================================================================
// Tool surface: registration + description
// =============================================================================

#[test]
fn tool_is_registered_in_definitions_and_builtin_names() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"create_inbound_webhook"),
        "create_inbound_webhook must appear in builtin_tool_names()"
    );
    let defs = saturn::tools::get_tool_definitions();
    assert!(
        defs.iter()
            .any(|t| t.name.as_str() == "create_inbound_webhook"),
        "create_inbound_webhook must appear in get_tool_definitions()"
    );
}

/// The tool description is what stops agents from inventing creative misuses
/// of webhooks. Guard the load-bearing phrases so a future refactor that
/// rewrites the description doesn't silently strip them.
#[test]
fn tool_description_warns_url_is_secret() {
    let defs = saturn::tools::get_tool_definitions();
    let t = defs
        .iter()
        .find(|t| t.name.as_str() == "create_inbound_webhook")
        .expect("create_inbound_webhook must be registered");
    let desc = t.description.as_deref().unwrap_or("");
    assert!(
        desc.contains("URL itself is the secret") || desc.contains("URL is the secret"),
        "description must call out URL-as-capability semantics: {desc}"
    );
    assert!(
        desc.contains("regenerate") || desc.contains("rotate") || desc.contains("delete"),
        "description must point at rotation as the leak response: {desc}"
    );
}

// =============================================================================
// Config helper: webhook_base()
// =============================================================================

fn cfg_with(host: &str, external: Option<&str>, port: u16) -> saturn::config::ApiConfig {
    saturn::config::ApiConfig {
        host: host.into(),
        port,
        external_base_url: external.map(|s| s.into()),
    }
}

#[test]
fn webhook_base_uses_external_base_url_when_set() {
    let cfg = cfg_with("0.0.0.0", Some("https://saturn.example.com"), 3000);
    assert_eq!(cfg.webhook_base().unwrap(), "https://saturn.example.com");
}

#[test]
fn webhook_base_strips_trailing_slash() {
    let cfg = cfg_with("0.0.0.0", Some("https://saturn.example.com/"), 3000);
    assert_eq!(cfg.webhook_base().unwrap(), "https://saturn.example.com");
}

#[test]
fn webhook_base_loopback_fallback_when_unset() {
    let cfg = cfg_with("127.0.0.1", None, 4242);
    assert_eq!(cfg.webhook_base().unwrap(), "http://localhost:4242");
}

#[test]
fn webhook_base_hard_fails_on_non_loopback_without_external() {
    let cfg = cfg_with("0.0.0.0", None, 3000);
    let err = cfg.webhook_base().unwrap_err();
    assert!(
        err.contains("external_base_url"),
        "error must point operator at the missing config key: {err}"
    );
}

#[test]
fn webhook_base_rejects_empty_external_url() {
    let cfg = cfg_with("0.0.0.0", Some("   "), 3000);
    assert!(cfg.webhook_base().is_err());
}

// =============================================================================
// DB-layer round trip: token write + lookup + last_received_at
// =============================================================================

#[tokio::test]
async fn webhook_db_round_trip_token_and_last_received() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;

    let cfg = serde_json::json!({
        "kind": "webhook",
        "context_prefix": null,
        "url": "/webhooks/seed-token",
        "last_received_at": null,
    })
    .to_string();
    let int = db::create_integration(
        &pool,
        "webhook",
        "webhook",
        "test_hook",
        &cfg,
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    db::set_webhook_token(&pool, &int.id, "seed-token-abc")
        .await
        .unwrap();

    // Lookup-by-token finds it.
    let found = db::get_webhook_integration_by_token(&pool, "seed-token-abc")
        .await
        .unwrap()
        .expect("integration must be findable by token");
    assert_eq!(found.id, int.id);

    // Wrong token misses (kind filter doesn't matter here, the token is unique).
    assert!(db::get_webhook_integration_by_token(&pool, "no-such-token")
        .await
        .unwrap()
        .is_none());

    // last_received_at update via json_set works.
    db::update_webhook_last_received(&pool, &int.id, 1_700_000_000)
        .await
        .unwrap();
    let after = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(
        after
            .config
            .get("last_received_at")
            .and_then(|v| v.as_i64()),
        Some(1_700_000_000),
        "last_received_at must round-trip through json_set"
    );
}

/// Lookup is restricted to `kind = 'webhook'` so a hypothetical future feature
/// reusing `webhook_token` on a different kind row can't accidentally let
/// inbound webhooks fire it.
#[tokio::test]
async fn webhook_lookup_kind_filter_excludes_non_webhook_rows() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "owner", None).await;

    let int = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "fake",
        "{}",
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    // Manually plant a token on a non-webhook row (DB allows it; only the
    // partial unique index applies). Then prove the lookup ignores it.
    sqlx::query("UPDATE integrations SET webhook_token = ? WHERE id = ?")
        .bind("smuggled-token")
        .bind(&int.id)
        .execute(&pool)
        .await
        .unwrap();

    assert!(
        db::get_webhook_integration_by_token(&pool, "smuggled-token")
            .await
            .unwrap()
            .is_none(),
        "non-webhook rows must not resolve via the webhook lookup, even with a matching token"
    );
}

// =============================================================================
// Receiver: HTTP-level behaviour
// =============================================================================

/// Helper: create a webhook integration with a known token and attach the
/// listed agents. Returns the integration id and the token.
async fn seed_webhook(
    pool: &sqlx::SqlitePool,
    creator_agent: &str,
    attached_agents: &[&str],
    context_prefix: Option<&str>,
) -> (String, String) {
    let token = format!("test_token_{}", uuid::Uuid::new_v4().simple());
    let cfg = serde_json::json!({
        "kind": "webhook",
        "context_prefix": context_prefix,
        "url": format!("/webhooks/{}", token),
        "last_received_at": null,
    })
    .to_string();
    let int = db::create_integration(
        pool,
        "webhook",
        "webhook",
        "test_hook",
        &cfg,
        true,
        "self_only",
        "agent",
        creator_agent,
    )
    .await
    .unwrap();
    db::set_webhook_token(pool, &int.id, &token).await.unwrap();
    for a in attached_agents {
        db::create_agent_integration(pool, a, &int.id)
            .await
            .unwrap();
    }
    (int.id, token)
}

#[tokio::test]
async fn receiver_valid_token_enqueues_message_and_updates_last_received() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .header("content-type", "application/json")
                .header("user-agent", "stripe-test/1.0")
                .body(Body::from(r#"{"event":"thing.happened"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    let msg = inbox
        .iter()
        .find(|m| {
            matches!(m.sender, db::MessageSender::System) && m.payload.contains("[trigger:webhook:")
        })
        .expect("system-sent webhook trigger should be in inbox");
    assert!(msg
        .payload
        .contains(&format!("[trigger:webhook:{}]", int_id)));
    assert!(msg.payload.contains("\"event\":\"thing.happened\""));
    // `User-Agent` is not stripped — sender identity is useful debugging info.
    assert!(msg.payload.contains("user-agent: stripe-test/1.0"));

    let after = db::get_integration(&pool, &int_id).await.unwrap().unwrap();
    assert!(
        after
            .config
            .get("last_received_at")
            .and_then(|v| v.as_i64())
            .is_some(),
        "last_received_at must be stamped after a successful inbound POST"
    );
}

#[tokio::test]
async fn receiver_unknown_token_returns_202_without_oracle_leak() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    // Don't seed any webhooks; this token is purely fictional.

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/webhooks/totally-fictional-token")
                .body(Body::from(""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::ACCEPTED,
        "unknown tokens must 202 to avoid existence-probing"
    );

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    assert!(inbox.is_empty(), "no message should land for unknown token");
}

#[tokio::test]
async fn receiver_strips_authorization_and_cookie_headers() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (_int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .header("authorization", "Bearer dont-leak-me-pls")
                .header("cookie", "session=secret-cookie-val")
                .header("x-saturn-webhook-signature", "internal-marker-do-not-echo")
                .header("x-custom-tag", "keep-me")
                .body(Body::from("payload"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    let msg = inbox
        .iter()
        .find(|m| m.payload.contains("[trigger:webhook:"))
        .unwrap();
    assert!(
        !msg.payload.contains("dont-leak-me-pls"),
        "Authorization value must not appear in the agent payload"
    );
    assert!(
        !msg.payload.contains("secret-cookie-val"),
        "Cookie value must not appear"
    );
    assert!(
        !msg.payload.contains("internal-marker-do-not-echo"),
        "X-Saturn-Webhook-* must not echo back"
    );
    assert!(
        msg.payload.contains("x-custom-tag: keep-me"),
        "non-sensitive headers should still surface"
    );
}

#[tokio::test]
async fn receiver_applies_context_prefix() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (_int_id, token) = seed_webhook(
        &pool,
        &target.id,
        &[&target.id],
        Some("Stripe production webhook"),
    )
    .await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::from("body content"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    let msg = inbox
        .iter()
        .find(|m| m.payload.contains("[trigger:webhook:"))
        .unwrap();
    let prefix_idx = msg
        .payload
        .find("Stripe production webhook")
        .expect("context_prefix must appear in payload");
    let body_idx = msg.payload.find("body content").unwrap();
    assert!(
        prefix_idx < body_idx,
        "context_prefix must come before the body section"
    );
}

#[tokio::test]
async fn receiver_fanouts_to_all_live_attached_skips_terminated() {
    let (app, pool) = crate::common::test_app().await;
    let alice = crate::common::create_test_agent(&pool, "alice", None).await;
    let bob = crate::common::create_test_agent(&pool, "bob", None).await;
    let charlie = crate::common::create_test_agent(&pool, "charlie", None).await;
    let (_int_id, token) =
        seed_webhook(&pool, &alice.id, &[&alice.id, &bob.id, &charlie.id], None).await;
    // Charlie is dead.
    db::transition_agent_status(
        &pool,
        &charlie.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::from("fanout"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    for live in [&alice.id, &bob.id] {
        let inbox = db::get_agent_inbox(&pool, live, true).await.unwrap();
        assert!(
            inbox.iter().any(|m| m.payload.contains("fanout")),
            "live agent {} must receive the trigger",
            live
        );
    }
    let charlie_inbox = db::get_agent_inbox(&pool, &charlie.id, true).await.unwrap();
    assert!(
        charlie_inbox.iter().all(|m| !m.payload.contains("fanout")),
        "terminated agent must NOT receive the trigger"
    );
}

#[tokio::test]
async fn receiver_emits_trigger_fired_and_message_sent_events() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let mut events_rx = events_tx.subscribe();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::from("payload-for-sse"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let mut saw_trigger = false;
    let mut saw_message = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    while std::time::Instant::now() < deadline && !(saw_trigger && saw_message) {
        match tokio::time::timeout(std::time::Duration::from_millis(20), events_rx.recv()).await {
            Ok(Ok(SystemEvent::TriggerFired {
                integration_id,
                agent_id,
                kind,
                ..
            })) => {
                assert_eq!(integration_id, int_id);
                assert_eq!(agent_id, target.id);
                assert_eq!(kind, "webhook");
                saw_trigger = true;
            }
            Ok(Ok(SystemEvent::MessageSent { to, .. })) if to == target.id => {
                saw_message = true;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw_trigger, "TriggerFired event must be emitted on inbound");
    assert!(saw_message, "MessageSent event must be emitted on inbound");
}

#[tokio::test]
async fn receiver_rejects_oversize_body() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (_int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    // 65KB > 64KB cap.
    let big = vec![b'x'; 65 * 1024];
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "axum's DefaultBodyLimit should reject before the handler runs"
    );

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    assert!(
        inbox.is_empty(),
        "rejected body must not have enqueued anything"
    );
}

#[tokio::test]
async fn receiver_handles_empty_body() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (_int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    let msg = inbox
        .iter()
        .find(|m| m.payload.contains("[trigger:webhook:"))
        .expect("empty-body POST must still enqueue");
    // Body section renders the explicit empty marker, not nothing — agents
    // should be able to tell "fired with no body" from "fired with body=null".
    assert!(
        msg.payload.contains("Body:\n(empty)"),
        "empty body must render the explicit (empty) marker, got: {}",
        msg.payload
    );
}

/// HTTP header names are case-insensitive (RFC 7230). Sanity-check that the
/// stripper handles uppercase + mixed-case variants — the production code
/// lowercases before matching, but a regression that reaches `.contains(name)`
/// directly would only fail with non-lowercase inputs.
#[tokio::test]
async fn receiver_strips_uppercase_and_mixed_case_sensitive_headers() {
    let (app, pool) = crate::common::test_app().await;
    let target = crate::common::create_test_agent(&pool, "target", None).await;
    let (_int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .header("AUTHORIZATION", "Bearer DO-NOT-LEAK-UPPERCASE")
                .header("Cookie", "session=DO-NOT-LEAK-MIXED")
                .header("X-Saturn-Webhook-Internal", "DO-NOT-ECHO-MIXED")
                .body(Body::from("payload"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
    let msg = inbox
        .iter()
        .find(|m| m.payload.contains("[trigger:webhook:"))
        .unwrap();
    assert!(!msg.payload.contains("DO-NOT-LEAK-UPPERCASE"));
    assert!(!msg.payload.contains("DO-NOT-LEAK-MIXED"));
    assert!(!msg.payload.contains("DO-NOT-ECHO-MIXED"));
}

/// When the integration exists but every attached agent is terminated, the
/// receiver returns 202 and updates `last_received_at` (operator can see the
/// URL fired) but does NOT emit `TriggerFired` — subscribers rely on
/// `TriggerFired` meaning "at least one agent saw this." Documented in
/// docs/api/sse.md.
#[tokio::test]
async fn receiver_suppresses_trigger_fired_when_zero_live_recipients() {
    let (app, pool, events_tx) = crate::common::test_app_with_events().await;
    let target = crate::common::create_test_agent(&pool, "doomed", None).await;
    let (int_id, token) = seed_webhook(&pool, &target.id, &[&target.id], None).await;
    db::transition_agent_status(
        &pool,
        &target.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .unwrap();

    let mut events_rx = events_tx.subscribe();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/webhooks/{}", token))
                .body(Body::from("nobody-listening"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // Drain events for a short window — must not see a TriggerFired for this id.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(20), events_rx.recv()).await {
            Ok(Ok(SystemEvent::TriggerFired { integration_id, .. }))
                if integration_id == int_id =>
            {
                panic!("TriggerFired must NOT fire when zero live recipients");
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }

    // last_received_at IS still stamped — operator wants visibility into URL fires.
    let after = db::get_integration(&pool, &int_id).await.unwrap().unwrap();
    assert!(
        after
            .config
            .get("last_received_at")
            .and_then(|v| v.as_i64())
            .is_some(),
        "last_received_at must still be stamped — URL fired even if nobody listened"
    );
}

// =============================================================================
// External base URL validation
// =============================================================================

#[test]
fn webhook_base_rejects_javascript_scheme() {
    let cfg = cfg_with("0.0.0.0", Some("javascript:alert(1)"), 3000);
    let err = cfg.webhook_base().unwrap_err();
    assert!(
        err.contains("http://") && err.contains("https://"),
        "scheme rejection must point at allowed values: {err}"
    );
}

#[test]
fn webhook_base_rejects_data_scheme() {
    let cfg = cfg_with("0.0.0.0", Some("data:text/html,<script>"), 3000);
    assert!(cfg.webhook_base().is_err());
}

#[test]
fn webhook_base_rejects_scheme_less_value() {
    // Common operator typo: forgot the scheme.
    let cfg = cfg_with("0.0.0.0", Some("saturn.example.com"), 3000);
    assert!(cfg.webhook_base().is_err());
}

#[test]
fn webhook_base_rejects_embedded_path() {
    let cfg = cfg_with("0.0.0.0", Some("https://saturn.example.com/v1"), 3000);
    let err = cfg.webhook_base().unwrap_err();
    assert!(
        err.contains("must not contain a path"),
        "path rejection must be operator-readable: {err}"
    );
}

#[test]
fn webhook_base_accepts_https_with_port() {
    let cfg = cfg_with("0.0.0.0", Some("https://saturn.example.com:8443"), 3000);
    assert_eq!(
        cfg.webhook_base().unwrap(),
        "https://saturn.example.com:8443"
    );
}

/// The default `/api/v1` body cap is 1MB. A 70KB POST to a /api/v1 endpoint
/// must still succeed (or fail for other reasons), proving the 64KB cap is
/// scoped to /webhooks/* and didn't accidentally tighten the rest of the API.
#[tokio::test]
async fn webhook_body_cap_does_not_leak_to_api_v1() {
    let (app, _pool, _events) = crate::common::test_app_with_events().await;
    // 70KB JSON-ish body → bigger than webhook cap, smaller than /api/v1's.
    let big = format!(
        r#"{{"display_name":"alice","pad":"{}"}}"#,
        "x".repeat(70 * 1024)
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    // Success-or-validation-error is fine; 413 would mean we accidentally
    // applied the webhook cap globally.
    assert_ne!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "/api/v1 must keep its 1MB ceiling, not inherit /webhooks's 64KB cap"
    );
}
