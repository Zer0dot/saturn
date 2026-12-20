//! `create_http_integration` tool + its credential-persistence path. exec()
//! needs a heavy ToolContext, so instead we verify: registration, the
//! purpose='integration_credential' callback-response handler (end-to-end via
//! HTTP API), and credential-authenticated outbound requests (via wiremock).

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

    // Prior create_http_integration call: row + callback pointing at it.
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
        saturn::db::NewCallback {
            question: Some("Provide the Slack token"),
            purpose: Some("integration_credential"),
            purpose_ref: Some(&int.id),
            ..saturn::db::NewCallback::new(
                &saturn::db::MessageSender::Agent(agent.id.clone()),
                None,
                3600,
            )
        },
    )
    .await
    .unwrap();

    // Subscribe BEFORE posting the answer so we capture IntegrationUpdated.
    let mut events_rx = events_tx.subscribe();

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

    let cred_name = format!("integration:{}", int.id);
    let cred = saturn::db::get_credential_by_name(&pool, &alice_id, &cred_name)
        .await
        .unwrap()
        .expect("credential row should exist");
    // Encrypted bytes start with a 12-byte random nonce — never equal to plaintext.
    assert_ne!(cred.encrypted_value, b"xoxb-test-token-123");
    assert!(cred.encrypted_value.len() >= 12 + 1 + 16); // nonce + at least 1 byte ciphertext + 16-byte tag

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
    // Regular ask_user callback (no purpose) must not persist a credential.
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
        saturn::db::NewCallback {
            question: Some("What's your favorite color?"),
            purpose: None,
            ..saturn::db::NewCallback::new(
                &saturn::db::MessageSender::Agent(agent.id.clone()),
                None,
                3600,
            )
        },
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
    // Wiremock binds loopback; the SSRF guard rejects 127.0.0.1, hence the bypass.
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // credential_id + auth_kind=bearer must send `Authorization: Bearer <token>`.
    let (_app, pool, cookie) = test_app_authed().await;
    let _ = cookie;
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .and(header("authorization", "Bearer xoxb-real-token"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "xoxb-real-token");
    let cred = saturn::db::create_credential(&pool, &user_id, "integration:test", blob)
        .await
        .unwrap();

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

    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(int_loaded.credential_id.as_deref(), Some(cred.id.as_str()));

    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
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

    // Unmatched wiremock requests 404 — success above proves the header was sent.
}

/// auth_kind=bot must send `Authorization: Bot <token>` (Discord-style), not
/// `Bearer` — regression guard for `apply_auth`'s prefix mapping.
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

    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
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

/// "bot" must be both advertised in the LLM-visible schema and accepted by
/// the validator, or agents cannot author Discord-style integrations.
#[tokio::test]
async fn create_http_integration_offers_and_accepts_bot_auth_kind() {
    let defs = saturn::tools::get_tool_definitions();
    let def = defs
        .iter()
        .find(|t| t.name.as_str() == "create_http_integration")
        .expect("create_http_integration registered");
    let schema = def.schema.clone().expect("create_http_integration schema");
    let kinds = schema["properties"]["auth_kind"]["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("auth_kind enum missing: {schema}"));
    assert!(kinds.contains(&serde_json::json!("bot")), "{kinds:?}");

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "creator", None).await;
    let mut accepted = Vec::new();
    for kind in kinds {
        let result = crate::common::exec_tool(
            &pool,
            &agent.id,
            "create_http_integration",
            serde_json::json!({
                "name": format!("int-{}", kind.as_str().unwrap()),
                "url": "http://93.184.216.34/api",
                "method": "POST",
                "headers": {},
                "body_schema": { "type": "object" },
                "auth_kind": kind,
                "tool_name": format!("post_{}", kind.as_str().unwrap()),
                "tool_description": "post"
            }),
        )
        .await;
        if let saturn::tools::ToolResult::Error(e) = result {
            panic!("advertised auth_kind {kind} rejected: {e}");
        }
        accepted.push(kind.clone());
    }
    assert_eq!(&accepted, kinds);

    let result = crate::common::exec_tool(
        &pool,
        &agent.id,
        "create_http_integration",
        serde_json::json!({
            "name": "int-unknown",
            "url": "http://93.184.216.34/api",
            "method": "POST",
            "headers": {},
            "body_schema": { "type": "object" },
            "auth_kind": "oauth_magic",
            "tool_name": "post_unknown",
            "tool_description": "post"
        }),
    )
    .await;
    assert!(
        matches!(result, saturn::tools::ToolResult::Error(_)),
        "an unadvertised auth_kind must be rejected"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM integrations WHERE kind = 'http'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count as usize,
        kinds.len(),
        "the rejected kind must not be stored"
    );
}

#[tokio::test]
async fn http_integration_without_credential_returns_pending_error() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // auth_kind=bearer with no credential_id must error, not send unauthenticated.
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
    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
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

/// `body_schema` drives both the tool schema and outbound JSON body; URL
/// `{{placeholder}}`s become required schema properties but are consumed
/// by templating, not sent in the body; Content-Type defaults to JSON.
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

    // Mock asserts body shape, JSON content-type, and substituted URL path.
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

    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({
            "user_id": "u-42",
            "text": "hello there",
            "priority": 3,
        }),
        &pool,
        "test-agent",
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

/// Caller `Content-Type` header wins over the `application/json` default.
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
    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;
    assert!(matches!(result, saturn::tools::ToolResult::Success(_)));
}

#[tokio::test]
async fn http_url_inline_substitutes_credential_into_url() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // auth_kind=url_inline: credential_lookup_name is decrypted and substituted
    // into the URL's `{{$credential}}` placeholder before sending.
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
        // No Authorization header — url_inline must not also add header auth.
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#))
        .mount(&mock)
        .await;

    // Credential name mirrors what a catalog install would produce.
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "12345:secret-token");
    let cred_name = "watcher:fake-watcher-id:TELEGRAM_BOT_TOKEN";
    saturn::db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();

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
        "test-agent",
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
    // wiremock fails on unmatched requests, so the path match proves substitution.
}

#[tokio::test]
async fn http_url_inline_without_placeholder_errors_clearly() {
    unsafe { std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1") };
    // url_inline without `{{$credential}}` in the URL must reject, not send.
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

    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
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
    // Missing credential_lookup_name row (pending ask_user) must error clearly.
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
    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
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

/// Pins the stored config bytes so typed serialization matches legacy rows.
#[tokio::test]
async fn create_http_integration_stores_legacy_config_bytes() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "creator", None).await;
    let result = crate::common::exec_tool(
        &pool,
        &agent.id,
        "create_http_integration",
        serde_json::json!({
            "name": "legacy",
            "url": "http://93.184.216.34/api",
            "method": "post",
            "headers": {"X-Trace": "1"},
            "body_schema": {"type": "object"},
            "auth_kind": "Bearer",
            "tool_name": "post_legacy",
            "tool_description": "post"
        }),
    )
    .await;
    let saturn::tools::ToolResult::Success(value) = result else {
        panic!("create failed");
    };
    let stored: String = sqlx::query_scalar("SELECT config FROM integrations WHERE id = ?")
        .bind(value["integration_id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        stored,
        r#"{"url":"http://93.184.216.34/api","method":"POST","headers":{"X-Trace":"1"},"body_schema":{"type":"object"},"auth_kind":"bearer","credential_status":"missing","tool_name":"post_legacy","tool_description":"post","response_mode":"inline","max_response_bytes":2097152}"#
    );
}
