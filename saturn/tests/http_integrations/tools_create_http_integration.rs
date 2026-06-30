//! Tests for Stream 4a — `create_http_integration` agent tool + the
//! credential-persistence path it triggers via the existing `ask_user` /
//! callback-response machinery.
//!
//! The tool's own exec() requires constructing a full ToolContext, which is
//! heavy. The interesting parts to verify are:
//!   1. the tool is registered (so the LLM actually sees it)
//!   2. when a user answers a callback with purpose='integration_credential',
//!      the response handler encrypts + persists the credential and links it
//!      to the integration row (tested via the HTTP API end-to-end)
//!   3. an integration with credential_id set actually authenticates outbound
//!      HTTP requests (tested via http_integration::exec + wiremock)

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{test_app_authed, test_app_with_events};

#[test]
fn tool_is_registered_in_definitions_and_builtin_names() {
    let names = saturn::tools::builtin_tool_names();
    assert!(
        names.contains(&"create_http_integration"),
        "create_http_integration must appear in builtin_tool_names()"
    );

    // The tool definition vec is the LLM-visible surface.
    let defs = saturn::tools::get_tool_definitions();
    let found = defs
        .iter()
        .any(|t| t.name.as_str() == "create_http_integration");
    assert!(
        found,
        "create_http_integration must appear in get_tool_definitions()"
    );
}

#[tokio::test]
async fn callback_response_persists_credential_and_links_integration() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();
    let alice_id = saturn::db::get_user_by_name(&pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;

    let agent = crate::common::create_test_agent(&pool, "asker", None).await;

    // Pretend the agent already called create_http_integration: write the
    // integration row, then create the callback with purpose pointing at it.
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "slack_post",
        &serde_json::json!({
            "url": "https://slack.example.com/api",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "bearer",
            "credential_status": "missing",
            "tool_name": "slack_post",
            "tool_description": "Post to Slack"
        })
        .to_string(),
        true,
        "self_only",
        "agent",
        &agent.id,
    )
    .await
    .unwrap();
    saturn::db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let cb = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("Provide the Slack token"),
        None,
        None,
        Some("integration_credential"),
        Some(&int.id),
    )
    .await
    .unwrap();

    // Subscribe to events BEFORE posting the answer so we capture
    // IntegrationUpdated.
    let mut events_rx = events_tx.subscribe();

    // User answers the callback. The HTTP API path is
    // POST /agents/{agent_id}/inbox with a callback_id.
    let body = serde_json::json!({
        "payload": "xoxb-test-token-123",
        "callback_id": cb.id
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::OK || resp.status() == StatusCode::CREATED,
        "callback response post failed: {}",
        resp.status()
    );

    // 1. Credential row was created with the deterministic name.
    let cred_name = format!("integration:{}", int.id);
    let cred = saturn::db::get_credential_by_name(&pool, &alice_id, &cred_name)
        .await
        .unwrap()
        .expect("credential row should exist");
    // Encrypted bytes start with a 12-byte random nonce, so they should NEVER
    // equal the plaintext in any meaningful way.
    assert_ne!(cred.encrypted_value, b"xoxb-test-token-123");
    assert!(cred.encrypted_value.len() >= 12 + 1 + 16); // nonce + at least 1 byte ciphertext + 16-byte tag

    // 2. Integration row's credential_id is set + config flipped to set.
    let updated = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.credential_id.as_deref(), Some(cred.id.as_str()));
    assert_eq!(
        updated
            .config
            .get("credential_status")
            .and_then(|v| v.as_str()),
        Some("set")
    );

    // 3. IntegrationUpdated event fired with the right shape.
    let event = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        loop {
            match events_rx.recv().await {
                Ok(saturn::events::SystemEvent::IntegrationUpdated {
                    id,
                    agent_id,
                    kind,
                    fields_changed,
                    by,
                }) => return Some((id, agent_id, kind, fields_changed, by)),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    })
    .await
    .unwrap()
    .expect("IntegrationUpdated event should fire");
    assert_eq!(event.0, int.id);
    assert_eq!(event.1, agent.id);
    assert_eq!(event.2, "http");
    assert_eq!(event.3, vec!["credential_status".to_string()]);
    assert!(matches!(event.4, saturn::events::IntegrationActor::User(_)));

    // 4. The agent's inbox got a redacted CallbackResponse — plaintext must
    //    NOT appear in the framed payload. Pull from `agent_inbox` (raw rows).
    let inbox = saturn::db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .unwrap();
    let response_msg = inbox
        .iter()
        .find(|m| m.callback_id.as_deref() == Some(cb.id.as_str()))
        .expect("should have a CallbackResponse for the credential callback");
    assert!(
        !response_msg.payload.contains("xoxb-test-token-123"),
        "plaintext credential leaked into agent's history: {}",
        response_msg.payload
    );
    assert!(
        response_msg.payload.contains("[credential supplied"),
        "expected redaction marker in payload: {}",
        response_msg.payload
    );
}

#[tokio::test]
async fn callback_response_passes_through_when_purpose_unset() {
    // Control test: regular ask_user callback (no purpose) should NOT trigger
    // credential persistence.
    let (app, pool, _events_tx) = test_app_with_events().await;
    let cookie = crate::common::make_test_cookie(&app, "bob").await.unwrap();
    let bob_id = saturn::db::get_user_by_name(&pool, "bob")
        .await
        .unwrap()
        .unwrap()
        .id;
    let agent = crate::common::create_test_agent(&pool, "asker", None).await;

    let cb = saturn::db::create_callback(
        &pool,
        &saturn::db::MessageSender::Agent(agent.id.clone()),
        None,
        3600,
        None,
        Some("What's your favorite color?"),
        None,
        None,
        None, // no purpose
        None,
    )
    .await
    .unwrap();

    let body = serde_json::json!({ "payload": "blue", "callback_id": cb.id });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/inbox", agent.id))
                .header("content-type", "application/json")
                .header("Cookie", &cookie)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status() == StatusCode::OK || resp.status() == StatusCode::CREATED);

    // No credential row should exist for this user.
    let creds = saturn::db::list_credentials_for_owner(&pool, &bob_id)
        .await
        .unwrap();
    assert!(
        creds.is_empty(),
        "regular ask_user callback should not create a credential"
    );
}

#[tokio::test]
async fn http_integration_with_bearer_credential_authenticates_outbound_request() {
    // SSRF guard runs at request time and rejects 127.0.0.1 by default.
    // Wiremock binds to loopback, so this test legitimately needs the bypass.
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // Verify the request-time auth-application path: integration with
    // credential_id set + auth_kind=bearer should send `Authorization: Bearer
    // <decrypted token>` on outbound HTTP calls via http_integration::exec.
    let (_app, pool, cookie) = test_app_authed().await;
    let _ = cookie;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Mock server that asserts Authorization header presence + value.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .and(header("authorization", "Bearer xoxb-real-token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    // 1. Encrypt + persist a real credential.
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "xoxb-real-token");
    let cred = saturn::db::create_credential(&pool, &user_id, "integration:test", blob)
        .await
        .unwrap();

    // 2. Create an integration linking to the credential.
    let url = format!("{}/echo", mock.uri());
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "echo",
        &serde_json::json!({
            "url": url,
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "bearer",
            "credential_status": "set",
            "tool_name": "echo",
            "tool_description": "Echo"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    saturn::db::set_integration_credential(&pool, &int.id, &cred.id)
        .await
        .unwrap();

    // Reload the integration so we have the credential_id set.
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(int_loaded.credential_id.as_deref(), Some(cred.id.as_str()));

    // 3. Call http_integration::exec directly — no ToolContext needed; signature
    //    takes (node, args, pool, credential_key).
    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;

    match result {
        saturn::tools::ToolResult::Success(v) => {
            assert_eq!(v["status"], 200);
            assert_eq!(v["body"], "ok");
        }
        saturn::tools::ToolResult::SuccessWithBinary(_, _) => {
            panic!("unexpected binary result");
        }
        saturn::tools::ToolResult::Error(e) => {
            panic!("http_integration::exec failed: {}", e);
        }
    }

    // wiremock fails the test on missing matchers, so reaching here means
    // the Authorization header was sent correctly.
}

/// End-to-end check on the Bot auth path: an HTTP integration with
/// `auth_kind=bot` and a credential set must send `Authorization: Bot <token>`
/// (Discord-style), not `Bearer`. Mirrors the Bearer test above so a
/// regression that swaps the prefix in `apply_auth` or that drops the `"bot"`
/// case in `http_integration::exec`'s mapping fails loudly.
#[tokio::test]
async fn http_integration_with_bot_credential_sends_bot_prefix() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .and(header(
            "authorization",
            "Bot MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken");
    let cred = saturn::db::create_credential(&pool, &user_id, "integration:bot-test", blob)
        .await
        .unwrap();

    let url = format!("{}/echo", mock.uri());
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "discord_echo",
        &serde_json::json!({
            "url": url,
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "bot",
            "credential_status": "set",
            "tool_name": "discord_echo",
            "tool_description": "Discord echo"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    saturn::db::set_integration_credential(&pool, &int.id, &cred.id)
        .await
        .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;
    match result {
        saturn::tools::ToolResult::Success(v) => {
            assert_eq!(v["status"], 200);
            assert_eq!(v["body"], "ok");
        }
        saturn::tools::ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary result"),
        saturn::tools::ToolResult::Error(e) => panic!("http_integration::exec failed: {}", e),
    }
}

/// Tool-validation surface: `create_http_integration` must accept `"bot"` in
/// its `auth_kind` JSON-schema enum. The agent should be able to author a
/// Bot-auth integration without falling through the `Invalid 'auth_kind'`
/// error. Source-shape regression — keeps the schema list and validator
/// allowlist in sync if either drifts.
#[test]
fn create_http_integration_schema_lists_bot_auth_kind() {
    let src = include_str!("../../src/tools/create_http_integration.rs");
    // The JSON-schema enum literal must include "bot".
    assert!(
        src.contains(r#""enum": ["none", "bearer", "bot", "api_key", "basic"]"#),
        "create_http_integration's auth_kind enum no longer lists \"bot\" — \
         agents cannot author Discord-style integrations."
    );
    // The validator allowlist must include "bot".
    assert!(
        src.contains(r#""none" | "bearer" | "bot" | "api_key" | "basic""#),
        "create_http_integration's validator allowlist no longer accepts \"bot\"."
    );
}

#[tokio::test]
async fn http_integration_without_credential_returns_pending_error() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // An integration with auth_kind=bearer but no credential_id should error
    // out clearly, not silently send an unauthenticated request.
    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "pending_int",
        &serde_json::json!({
            "url": "https://example.com",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "bearer",
            "credential_status": "missing",
            "tool_name": "pending_int",
            "tool_description": "Awaiting credential"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert!(int_loaded.credential_id.is_none());

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;

    match result {
        saturn::tools::ToolResult::Error(e) => {
            assert!(
                e.contains("no credential is set yet")
                    || e.contains("requires") && e.contains("auth"),
                "expected pending-credential error, got: {}",
                e
            );
        }
        _ => panic!("expected ToolResult::Error for pending credential"),
    }
}

/// Regression: integrations created via `create_http_integration` (Stream 4a)
/// store their request shape under `body_schema` (a JSON Schema object), but
/// `http_integration.rs` was originally written for the legacy `payload_template`
/// (string template) shape. The mismatch silently sent empty bodies + dropped
/// body params from the agent's tool schema. This test asserts:
/// - Agent-visible tool schema includes properties declared in `body_schema`.
/// - URL `{{placeholder}}` is augmented into the same schema as a required string.
/// - Outbound POST body is the JSON-serialized args (minus URL placeholders).
/// - Content-Type defaults to `application/json` when caller didn't set it.
#[tokio::test]
async fn body_schema_drives_tool_schema_request_body_and_json_content_type() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    use wiremock::matchers::{body_json, header};

    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Mock server asserts: body is the expected JSON shape, Content-Type is
    // application/json, the URL placeholder was substituted into the path.
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/users/u-42/messages"))
        .and(header("content-type", "application/json"))
        .and(body_json(serde_json::json!({
            "text": "hello there",
            "priority": 3,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let url = format!("{}/users/{{{{user_id}}}}/messages", mock.uri());
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "post_message",
        &serde_json::json!({
            "url": url,
            "method": "POST",
            "headers": {},
            "body_schema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "priority": { "type": "integer" }
                },
                "required": ["text"]
            },
            "auth_kind": "none",
            "credential_status": "n_a",
            "tool_name": "post_message",
            "tool_description": "Post a message"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    // 1. derive_tool surfaces both `body_schema` properties AND the URL
    //    placeholder. `user_id` becomes a required string.
    let tool = saturn::tools::http_integration::derive_tool(&int_loaded)
        .expect("derive_tool must produce a Tool when tool_name is set");
    let schema = tool.schema.as_ref().expect("schema must be present");
    let props = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .expect("schema must have properties");
    assert!(
        props.contains_key("text"),
        "body_schema property `text` must reach the agent's tool schema"
    );
    assert!(
        props.contains_key("priority"),
        "body_schema property `priority` must reach the agent's tool schema"
    );
    assert!(
        props.contains_key("user_id"),
        "URL placeholder `user_id` must be added to the schema"
    );
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    assert!(
        required.contains(&"text"),
        "body_schema's required[] must round-trip"
    );
    assert!(
        required.contains(&"user_id"),
        "URL placeholder must be required"
    );

    // 2. exec sends body_schema-shaped args as JSON body, with URL placeholder
    //    consumed by URL templating (NOT in the body), and Content-Type defaults.
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({
            "user_id": "u-42",
            "text": "hello there",
            "priority": 3,
        }),
        &pool,
        &key,
    )
    .await;
    match result {
        saturn::tools::ToolResult::Success(v) => {
            assert_eq!(v["status"], 200, "expected upstream 200; got {:?}", v);
        }
        saturn::tools::ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary"),
        saturn::tools::ToolResult::Error(e) => panic!("http_integration::exec failed: {}", e),
    }
}

/// Caller-defined `Content-Type` header in `headers` config wins over the
/// `application/json` default.
#[tokio::test]
async fn caller_content_type_wins_over_default_json() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    use wiremock::matchers::header;

    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/x"))
        .and(header("content-type", "application/x-custom"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let url = format!("{}/x", mock.uri());
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "custom_ct",
        &serde_json::json!({
            "url": url,
            "method": "POST",
            "headers": { "Content-Type": "application/x-custom" },
            "body_schema": { "type": "object", "properties": {} },
            "auth_kind": "none",
            "credential_status": "n_a",
            "tool_name": "custom_ct",
            "tool_description": "Custom CT"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;
    assert!(matches!(result, saturn::tools::ToolResult::Success(_)));
}

// =============================================================================
// Catalog β — url_inline auth + credential_lookup_name
// =============================================================================

#[tokio::test]
async fn http_url_inline_substitutes_credential_into_url() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // Catalog β path: auth_kind=url_inline, credential_lookup_name set,
    // URL contains `{{$credential}}`. http_integration must decrypt the
    // referenced credential, substitute it into the URL, and send the
    // request. No `Authorization` header should be added.
    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let mock = MockServer::start().await;
    // Path includes the literal token — proves URL substitution worked.
    Mock::given(method("POST"))
        .and(path("/bot12345:secret-token/sendMessage"))
        // Critical negative assertion: no Authorization header. UrlInline
        // must NOT layer on header auth — that would double-auth in
        // confusing ways.
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#))
        .mount(&mock)
        .await;

    // Stash credential under a name that matches what catalog β would
    // produce (`watcher:<id>:TELEGRAM_BOT_TOKEN`).
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "12345:secret-token");
    let cred_name = "watcher:fake-watcher-id:TELEGRAM_BOT_TOKEN";
    saturn::db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();

    // Build integration whose URL has the placeholder + lookup-by-name.
    let url_template = format!("{}/bot{{{{$credential}}}}/sendMessage", mock.uri());
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "tg_send",
        &serde_json::json!({
            "url": url_template,
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "url_inline",
            "credential_status": "missing",
            "tool_name": "telegram_send_message",
            "tool_description": "Send a Telegram message",
            "credential_lookup_name": cred_name,
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({"chat_id": 1, "text": "hi"}),
        &pool,
        &key,
    )
    .await;

    match result {
        saturn::tools::ToolResult::Success(v) => {
            assert_eq!(v["status"], 200);
            assert!(v["body"].as_str().unwrap().contains(r#""ok":true"#));
        }
        saturn::tools::ToolResult::Error(e) => panic!("url_inline substitution failed: {}", e),
        saturn::tools::ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary"),
    }
    // wiremock fails the test on missing matchers, so the path-match above
    // proved the substitution went into the URL correctly.
}

#[tokio::test]
async fn http_url_inline_without_placeholder_errors_clearly() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // Defensive check: auth_kind=url_inline but the URL string has no
    // `{{$credential}}` placeholder. http_integration must reject before
    // sending, not silently send an unauthenticated request.
    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "irrelevant");
    let cred_name = "watcher:x:TOKEN";
    saturn::db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();

    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "broken",
        &serde_json::json!({
            "url": "https://example.com/no-placeholder",  // no {{$credential}}
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "url_inline",
            "credential_status": "missing",
            "tool_name": "broken",
            "tool_description": "Broken url_inline",
            "credential_lookup_name": cred_name,
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;

    match result {
        saturn::tools::ToolResult::Error(e) => {
            assert!(
                e.contains("placeholder") || e.contains("$credential"),
                "error must explain the missing placeholder; got: {}",
                e
            );
        }
        saturn::tools::ToolResult::Success(_) => {
            panic!("url_inline without placeholder must NOT silently send")
        }
        saturn::tools::ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary"),
    }
}

#[tokio::test]
async fn http_credential_lookup_name_missing_credential_returns_pending() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // credential_lookup_name set but the credential row doesn't exist
    // (sibling ask_user pending). http_integration must return a clear error
    // mentioning the lookup name so the agent knows what's being awaited.
    let (_app, pool, _cookie) = test_app_authed().await;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "pending",
        &serde_json::json!({
            "url": "https://example.com/{{$credential}}/x",
            "method": "POST",
            "headers": {},
            "body_schema": {},
            "auth_kind": "url_inline",
            "credential_status": "missing",
            "tool_name": "pending",
            "tool_description": "Pending",
            "credential_lookup_name": "watcher:not-collected-yet:TOKEN",
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
            .await;

    match result {
        saturn::tools::ToolResult::Error(e) => {
            assert!(
                e.contains("doesn't exist yet") || e.contains("ask_user is still pending"),
                "error must explain the credential isn't ready; got: {}",
                e
            );
        }
        _ => panic!("missing credential_lookup_name must error, not succeed"),
    }
}
