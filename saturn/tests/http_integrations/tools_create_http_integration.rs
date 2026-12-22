//! `create_http_integration`: the `integration_credential` callback answer
//! over REST, and credential-authenticated outbound requests via wiremock.

use axum::http::StatusCode;
use saturn::db::{self, MessageSender, NewCallback};
use saturn::events::{IntegrationActor, SystemEvent};
use serde_json::{json, Value};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{allow_loopback, credential, exec_http, http_row, user};
use crate::common::{
    create_test_agent, drain, exec_tool, scalar, test_app_with_events, test_pool, Api,
    ToolResultExt,
};

async fn answer(api: &Api, agent_id: &str, callback_id: &str, payload: &str) {
    let uri = format!("/api/v1/agents/{agent_id}/inbox");
    let body = json!({ "payload": payload, "callback_id": callback_id });
    api.post(&uri, body).await.is(StatusCode::CREATED);
}

#[tokio::test]
async fn callback_response_persists_credential_and_links_integration() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let alice = Api::login(&app, "alice").await;
    let alice_id = user(&pool, "alice").await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let config = json!({
        "url": "https://slack.example.com/api",
        "auth_kind": "bearer",
        "credential_status": "missing",
        "tool_description": "Post to Slack",
    });
    let int = http_row(&pool, ("agent", &agent.id), "slack_post", config).await;
    db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();
    let asker = MessageSender::Agent(agent.id.clone());
    let new = NewCallback {
        question: Some("Provide the Slack token"),
        purpose: Some("integration_credential"),
        purpose_ref: Some(&int.id),
        ..NewCallback::new(&asker, None, 3600)
    };
    let cb = db::create_callback(&pool, new).await.unwrap();
    let mut events_rx = events_tx.subscribe();

    answer(&alice, &agent.id, &cb.id, "xoxb-test-token-123").await;

    let cred_name = format!("integration:{}", int.id);
    let cred = db::get_credential_by_name(&pool, &alice_id, &cred_name)
        .await
        .unwrap()
        .expect("credential row should exist");
    assert_ne!(cred.encrypted_value, b"xoxb-test-token-123");
    // 12-byte nonce + at least 1 byte of ciphertext + 16-byte tag.
    assert!(cred.encrypted_value.len() >= 12 + 1 + 16);
    let updated = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
    assert_eq!(updated.credential_id.as_deref(), Some(cred.id.as_str()));
    assert_eq!(updated.config["credential_status"], "set");

    let event = drain(&mut events_rx)
        .into_iter()
        .find_map(|e| match e {
            SystemEvent::IntegrationUpdated {
                id,
                agent_id,
                kind,
                fields_changed,
                by,
            } => Some((id, agent_id, kind, fields_changed, by)),
            _ => None,
        })
        .expect("IntegrationUpdated event should fire");
    assert_eq!(event.0, int.id);
    assert_eq!(event.1, agent.id);
    assert_eq!(event.2, "http");
    assert_eq!(event.3, vec!["credential_status".to_string()]);
    assert!(matches!(event.4, IntegrationActor::User(_)));

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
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

/// A regular ask_user callback (no purpose) must not persist a credential.
#[tokio::test]
async fn callback_response_passes_through_when_purpose_unset() {
    let (app, pool, _events_tx) = test_app_with_events().await;
    let bob = Api::login(&app, "bob").await;
    let bob_id = user(&pool, "bob").await;
    let agent = create_test_agent(&pool, "asker", None).await;
    let asker = MessageSender::Agent(agent.id.clone());
    let new = NewCallback {
        question: Some("What's your favorite color?"),
        ..NewCallback::new(&asker, None, 3600)
    };
    let cb = db::create_callback(&pool, new).await.unwrap();

    answer(&bob, &agent.id, &cb.id, "blue").await;

    let creds = db::list_credentials_for_owner(&pool, &bob_id)
        .await
        .unwrap();
    assert!(
        creds.is_empty(),
        "regular ask_user callback should not create a credential"
    );
}

/// The stored credential is sent with the auth kind's prefix: `Bearer`, or
/// Discord-style `Bot` (pins `apply_auth`'s prefix mapping).
#[tokio::test]
async fn header_auth_kinds_send_their_prefix_with_the_credential() {
    allow_loopback();
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    for (auth_kind, secret, expected, cred_name) in [
        (
            "bearer",
            "xoxb-real-token",
            "Bearer xoxb-real-token",
            "integration:test",
        ),
        (
            "bot",
            "MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken",
            "Bot MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken",
            "integration:bot-test",
        ),
    ] {
        // Unmatched wiremock requests 404, so a 200 proves the header.
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/echo"))
            .and(header("authorization", expected))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&mock)
            .await;
        let cred = credential(&pool, &user_id, cred_name, secret).await;
        let config = json!({
            "url": format!("{}/echo", mock.uri()),
            "auth_kind": auth_kind,
            "credential_status": "set",
        });
        let title = format!("{auth_kind}_echo");
        let int = http_row(&pool, ("user", &user_id), &title, config).await;
        db::set_integration_credential(&pool, &int.id, &cred)
            .await
            .unwrap();
        let stored = db::get_integration(&pool, &int.id).await.unwrap().unwrap();
        assert_eq!(stored.credential_id.as_deref(), Some(cred.as_str()));

        let v = exec_http(&pool, &int, json!({})).await.ok();
        assert_eq!(v["status"], 200, "{auth_kind}");
        assert_eq!(v["body"], "ok", "{auth_kind}");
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
    assert!(kinds.contains(&json!("bot")), "{kinds:?}");

    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    let create = |kind: &Value| {
        let kind_name = kind.as_str().unwrap();
        json!({
            "name": format!("int-{kind_name}"),
            "url": "http://93.184.216.34/api",
            "method": "POST",
            "headers": {},
            "body_schema": { "type": "object" },
            "auth_kind": kind,
            "tool_name": format!("post_{kind_name}"),
            "tool_description": "post"
        })
    };
    for kind in kinds {
        let result = exec_tool(&pool, &agent.id, "create_http_integration", create(kind)).await;
        if let saturn::tools::ToolResult::Error(e) = result {
            panic!("advertised auth_kind {kind} rejected: {e}");
        }
    }

    let unknown = create(&json!("oauth_magic"));
    exec_tool(&pool, &agent.id, "create_http_integration", unknown)
        .await
        .err();
    let sql = "SELECT COUNT(*) FROM integrations WHERE kind = 'http'";
    let count: i64 = scalar(&pool, sql, &[]).await;
    assert_eq!(
        count as usize,
        kinds.len(),
        "the rejected kind must not be stored"
    );
}

/// A credential that is missing or has nowhere to go errors instead of
/// sending the request unauthenticated.
#[tokio::test]
async fn unusable_credential_errors_instead_of_sending() {
    allow_loopback();
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    credential(&pool, &user_id, "watcher:x:TOKEN", "irrelevant").await;
    for (title, url, auth_kind, lookup, expected) in [
        (
            "pending_int",
            "https://example.com",
            "bearer",
            None,
            "requires auth but no credential is set yet",
        ),
        (
            "broken",
            "https://example.com/no-placeholder",
            "url_inline",
            Some("watcher:x:TOKEN"),
            "URL has no `{{$credential}}` placeholder",
        ),
        (
            "pending",
            "https://example.com/{{$credential}}/x",
            "url_inline",
            Some("watcher:not-collected-yet:TOKEN"),
            "doesn't exist yet. The sibling integration's ask_user is still pending",
        ),
    ] {
        let config = json!({
            "url": url,
            "auth_kind": auth_kind,
            "credential_status": "missing",
            "credential_lookup_name": lookup,
        });
        let int = http_row(&pool, ("user", &user_id), title, config).await;
        assert!(int.credential_id.is_none(), "{title}");
        let error = exec_http(&pool, &int, json!({})).await.err();
        assert!(error.contains(expected), "{title}: {error}");
    }
}

/// `body_schema` drives both the tool schema and outbound JSON body; URL
/// `{{placeholder}}`s become required schema properties but are consumed
/// by templating, not sent in the body; Content-Type defaults to JSON.
#[tokio::test]
async fn body_schema_drives_tool_schema_request_body_and_json_content_type() {
    allow_loopback();
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/users/u-42/messages"))
        .and(header("content-type", "application/json"))
        .and(body_json(json!({ "text": "hello there", "priority": 3 })))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;
    let config = json!({
        "url": format!("{}/users/{{{{user_id}}}}/messages", mock.uri()),
        "body_schema": {
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "priority": { "type": "integer" }
            },
            "required": ["text"]
        },
    });
    let int = http_row(&pool, ("user", &user_id), "post_message", config).await;

    let tool = saturn::tools::http_integration::derive_tool(&int)
        .expect("derive_tool must produce a Tool when tool_name is set");
    let schema = tool.schema.as_ref().expect("schema must be present");
    let props = schema["properties"]
        .as_object()
        .expect("schema must have properties");
    for (prop, why) in [
        ("text", "body_schema property must reach the tool schema"),
        (
            "priority",
            "body_schema property must reach the tool schema",
        ),
        ("user_id", "URL placeholder must be added to the schema"),
    ] {
        assert!(props.contains_key(prop), "{prop}: {why}");
    }
    let required = schema["required"].as_array().unwrap();
    assert!(
        required.contains(&json!("text")),
        "body_schema's required[] must round-trip"
    );
    assert!(
        required.contains(&json!("user_id")),
        "URL placeholder must be required"
    );

    let args = json!({ "user_id": "u-42", "text": "hello there", "priority": 3 });
    let v = exec_http(&pool, &int, args).await.ok();
    assert_eq!(v["status"], 200, "expected upstream 200; got {v:?}");
}

/// Caller `Content-Type` header wins over the `application/json` default.
#[tokio::test]
async fn caller_content_type_wins_over_default_json() {
    allow_loopback();
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/x"))
        .and(header("content-type", "application/x-custom"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;
    let config = json!({
        "url": format!("{}/x", mock.uri()),
        "headers": { "Content-Type": "application/x-custom" },
        "body_schema": { "type": "object", "properties": {} },
    });
    let int = http_row(&pool, ("user", &user_id), "custom_ct", config).await;
    exec_http(&pool, &int, json!({})).await.ok();
}

/// `url_inline` decrypts `credential_lookup_name` into the URL's
/// `{{$credential}}` and adds no header auth.
#[tokio::test]
async fn http_url_inline_substitutes_credential_into_url() {
    allow_loopback();
    let pool = test_pool().await;
    let user_id = user(&pool, "test_user").await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bot12345:secret-token/sendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#))
        .mount(&mock)
        .await;
    let cred_name = "watcher:fake-watcher-id:TELEGRAM_BOT_TOKEN";
    credential(&pool, &user_id, cred_name, "12345:secret-token").await;
    let config = json!({
        "url": format!("{}/bot{{{{$credential}}}}/sendMessage", mock.uri()),
        "auth_kind": "url_inline",
        "credential_status": "missing",
        "tool_name": "telegram_send_message",
        "credential_lookup_name": cred_name,
    });
    let int = http_row(&pool, ("user", &user_id), "tg_send", config).await;

    let v = exec_http(&pool, &int, json!({"chat_id": 1, "text": "hi"}))
        .await
        .ok();
    assert_eq!(v["status"], 200);
    assert!(v["body"].as_str().unwrap().contains(r#""ok":true"#));
    let requests = mock.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));
}

/// Pins the stored config bytes so typed serialization matches legacy rows.
#[tokio::test]
async fn create_http_integration_stores_legacy_config_bytes() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    let args = json!({
        "name": "legacy",
        "url": "http://93.184.216.34/api",
        "method": "post",
        "headers": {"X-Trace": "1"},
        "body_schema": {"type": "object"},
        "auth_kind": "Bearer",
        "tool_name": "post_legacy",
        "tool_description": "post"
    });
    let value = exec_tool(&pool, &agent.id, "create_http_integration", args)
        .await
        .ok();
    let id = value["integration_id"].as_str().unwrap();
    let sql = "SELECT config FROM integrations WHERE id = ?";
    let stored: String = scalar(&pool, sql, &[id]).await;
    assert_eq!(
        stored,
        r#"{"url":"http://93.184.216.34/api","method":"POST","headers":{"X-Trace":"1"},"body_schema":{"type":"object"},"auth_kind":"bearer","credential_status":"missing","tool_name":"post_legacy","tool_description":"post","response_mode":"inline","max_response_bytes":2097152}"#
    );
}
