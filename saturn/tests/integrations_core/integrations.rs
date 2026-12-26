//! The `/agents/{id}/integrations` REST surface. HTTP integrations run end to
//! end; other kinds are refused with a pointer at their agent tool.

use axum::http::{Method, StatusCode};
use saturn::db;
use saturn::events::{EventBus, IntegrationActor, SystemEvent};
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::{allow_loopback, seed_attached};
use crate::common::{
    create_test_agent, drain, http_create_body, pid_alive, test_app_with_events, test_pool,
    wait_for, wait_until, Api,
};

/// Only rows still `missing` for the landed lookup name flip to `set`;
/// already-set rows must not re-appear (would double-toast the UI).
#[tokio::test]
async fn upgrade_companion_http_flips_only_missing_rows_for_the_lookup() {
    for (label, status, lookup, flips) in [
        (
            "missing row",
            Some("missing"),
            "watcher:fake-watcher-id:TELEGRAM_BOT_TOKEN",
            true,
        ),
        (
            "nothing matches",
            None,
            "watcher:does-not-exist:TOKEN",
            false,
        ),
        ("already set", Some("set"), "watcher:w-1:T", false),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "T", None).await;
        let mut seeded = None;
        if let Some(status) = status {
            let config = json!({
                "url": "https://example.test",
                "method": "GET",
                "headers": {},
                "body_schema": {"type": "object"},
                "auth_kind": "url_inline",
                "credential_lookup_name": lookup,
                "credential_status": status,
                "tool_name": format!("test_tool_{}", uuid::Uuid::new_v4()),
                "tool_description": "test",
            });
            seeded = Some(
                seed_attached(&pool, "http", &agent.id, "telegram", config)
                    .await
                    .id,
            );
        }

        let upgraded = db::upgrade_http_integrations_for_credential_lookup(&pool, lookup)
            .await
            .unwrap();
        let expected: Vec<String> = seeded.iter().filter(|_| flips).cloned().collect();
        assert_eq!(upgraded, expected, "{label}");
        if let Some(id) = seeded {
            let row = db::get_integration(&pool, &id).await.unwrap().unwrap();
            assert_eq!(row.config["credential_status"], "set", "{label}");
        }
    }
}

#[tokio::test]
async fn rest_watcher_detail_hides_legacy_errors_without_mutating_stored_config() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    for (version, error, shown) in [
        (None, "omitted-secret-must-not-leak", json!([])),
        (Some(0), "zero-secret-must-not-leak", json!([])),
        (
            Some(1),
            "safe-current-diagnostic",
            json!(["safe-current-diagnostic"]),
        ),
    ] {
        let mut config = json!({
            "poll_command": "true",
            "interval_seconds": 60,
            "on_fire_message": "fired",
            "last_errors": [error],
        });
        if let Some(version) = version {
            config["last_errors_version"] = json!(version);
        }
        let title = "legacy-error-boundary";
        let watcher = seed_attached(&pool, "watcher", &agent.id, title, config).await;

        let uri = format!("/api/v1/agents/{}/integrations/{}", agent.id, watcher.id);
        let detail = api.get(&uri).await.ok();
        assert_eq!(detail["config"]["last_errors"], shown, "{error}");
        if shown == json!([]) {
            assert!(!detail.to_string().contains(error), "{error} leaked");
        }
        let stored = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.config["last_errors"],
            json!([error]),
            "read boundary must not rewrite private stored legacy diagnostics"
        );
    }
}

#[tokio::test]
async fn http_integration_full_crud_round_trip() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let list_uri = format!("/api/v1/agents/{}/integrations", agent.id);

    let body = http_create_body("send_thing", "https://example.com/api");
    let created = api.post(&list_uri, body).await.is(StatusCode::CREATED);
    let int_id = created["id"].as_str().unwrap();
    assert_eq!(created["kind"], "http");
    assert_eq!(created["name"], "send_thing");
    assert_eq!(created["scope"], "self_only");
    assert!(created["created_by"].is_object());
    assert!(created["created_by_agent"].is_null());
    assert_eq!(created["config"]["kind"], "http");
    assert_eq!(created["config"]["credential_status"], "n_a"); // auth_kind=none

    let list = api.get(&list_uri).await.ok();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], int_id);
    assert_eq!(list[0]["status"], "n_a");
    assert!(
        list[0].get("config").is_none(),
        "summary form has no config"
    );

    let uri = format!("{list_uri}/{int_id}");
    let detail = api.get(&uri).await.ok();
    assert_eq!(detail["id"], int_id);
    assert_eq!(detail["config"]["kind"], "http");
    assert_eq!(detail["config"]["url"], "https://example.com/api");

    let rename = json!({ "name": "renamed_thing" });
    assert_eq!(api.put(&uri, rename).await.ok()["name"], "renamed_thing");
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    api.get(&uri).await.is(StatusCode::NOT_FOUND);
}

/// An MCP integration's name is part of its tools' names.
#[tokio::test]
async fn renaming_an_mcp_integration_follows_the_rules_for_creating_one() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let config = json!({"command": "unused", "args": []});
    seed_attached(&pool, "mcp", &agent.id, "taken", config.clone()).await;
    let row = seed_attached(&pool, "mcp", &agent.id, "old name", config).await;
    let uri = format!("/api/v1/agents/{}/integrations/{}", agent.id, row.id);
    let long = "x".repeat(33);
    for name in ["taken", "two words", "caf\u{e9}", "", &long] {
        let refused = api.put(&uri, json!({ "name": name })).await;
        let refused = refused.is(StatusCode::BAD_REQUEST);
        assert_eq!(refused["code"], "invalid_name", "{name:?}: {refused}");
    }
    for name in ["old name", "notes-2"] {
        let renamed = api.put(&uri, json!({ "name": name })).await.ok();
        assert_eq!(renamed["name"], name);
    }
}

#[tokio::test]
async fn http_create_with_bearer_no_token_is_pending() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let mut bearer = http_create_body("auth_thing", "https://example.com/api");
    bearer["auth_kind"] = json!("bearer");
    let created = api.post(&uri, bearer).await.is(StatusCode::CREATED);
    assert_eq!(created["config"]["credential_status"], "missing");
}

/// Creates that never reach a row: inline credentials, unknown agents,
/// forbidden headers and every non-http kind (those use agent tools).
#[tokio::test]
async fn http_create_refusals_leave_no_row() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let mut with_token = http_create_body("auth_thing", "https://example.com/api");
    with_token["auth_kind"] = json!("bearer");
    with_token["credential_token"] = json!("tok-123");
    let mut sneaky = http_create_body("sneaky", "https://example.com/api");
    sneaky["headers"] = json!({ "Authorization": "Bearer sneaky" });
    let mcp = json!({
        "kind": "mcp",
        "name": "slack",
        "server_target": "npx @modelcontextprotocol/server-slack",
        "server_kind": "stdio"
    });
    let schedule = json!({
        "kind": "schedule",
        "name": "morning",
        "cron": "0 8 * * *",
        "message": "weather plz"
    });
    let webhook = json!({ "kind": "webhook", "name": "inbound" });
    let watcher = json!({
        "kind": "watcher",
        "name": "tg",
        "poll_command": "curl -sS https://api.telegram.org/...",
        "interval_seconds": 0,
        "on_fire_message": "New: {stdout}"
    });
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    for (label, target, body, status, code, hint) in [
        (
            "inline token",
            uri.clone(),
            with_token,
            StatusCode::NOT_IMPLEMENTED,
            Some("credential_persistence_not_wired"),
            None,
        ),
        (
            "unknown agent",
            "/api/v1/agents/no-such-agent/integrations".to_string(),
            http_create_body("x", "https://example.com"),
            StatusCode::NOT_FOUND,
            None,
            None,
        ),
        (
            "forbidden header",
            uri.clone(),
            sneaky,
            StatusCode::BAD_REQUEST,
            Some("invalid_header"),
            None,
        ),
        (
            "mcp",
            uri.clone(),
            mcp,
            unprocessable,
            Some("use_agent_tool"),
            None,
        ),
        ("schedule", uri.clone(), schedule, unprocessable, None, None),
        ("webhook", uri.clone(), webhook, unprocessable, None, None),
        (
            "watcher",
            uri.clone(),
            watcher,
            unprocessable,
            Some("use_agent_tool"),
            Some("create_watcher"),
        ),
    ] {
        let reply = api.post(&target, body).await;
        assert_eq!(reply.status, status, "{label}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{label}");
        }
        if let Some(hint) = hint {
            let error = reply.body["error"].as_str().unwrap();
            assert!(error.contains(hint), "{label}: {error}");
        }
    }
    assert!(db::list_integrations(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn integration_created_and_deleted_events_are_emitted() {
    let (app, pool, events_tx) = test_app_with_events().await;
    let alice = Api::login(&app, "alice").await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let mut events_rx = events_tx.subscribe();

    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let body = http_create_body("evt_thing", "https://example.com/api");
    let created = alice.post(&uri, body).await.is(StatusCode::CREATED);
    let int_id = created["id"].as_str().unwrap();
    let (event_agent, event_kind, by) = drain(&mut events_rx)
        .into_iter()
        .find_map(|e| match e {
            SystemEvent::IntegrationCreated {
                agent_id, kind, by, ..
            } => Some((agent_id, kind, by)),
            _ => None,
        })
        .expect("IntegrationCreated event");
    assert_eq!(event_agent, agent.id);
    assert_eq!(event_kind, "http");
    assert!(matches!(by, IntegrationActor::User(_)));

    let uri = format!("{uri}/{int_id}");
    alice.delete(&uri).await.is(StatusCode::NO_CONTENT);
    let deleted = drain(&mut events_rx).into_iter().find_map(|e| match e {
        SystemEvent::IntegrationDeleted {
            id, agent_id, kind, ..
        } => Some((id, agent_id, kind)),
        _ => None,
    });
    let expected = (int_id.to_string(), agent.id.clone(), "http".to_string());
    assert_eq!(deleted, Some(expected), "IntegrationDeleted event");
}

#[tokio::test]
async fn test_endpoint_hits_real_server_and_returns_status() {
    allow_loopback();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&mock)
        .await;
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let body = http_create_body("echo", &format!("{}/echo", mock.uri()));
    let created = api.post(&uri, body).await.is(StatusCode::CREATED);
    let test_uri = format!("{uri}/{}/test", created["id"].as_str().unwrap());

    let payload = json!({ "payload": { "ping": "pong" } });
    let result = api.post(&test_uri, payload).await.ok();
    assert_eq!(result["ok"], true);
    assert_eq!(result["status"], 200);
    assert_eq!(result["body_preview"], "ok");
}

/// Upstream failure is a 502 with the same envelope, plus an event.
#[tokio::test]
async fn test_endpoint_emits_event_on_failure() {
    allow_loopback();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fail"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&mock)
        .await;
    let (app, pool, events_tx) = test_app_with_events().await;
    let alice = Api::login(&app, "alice").await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let body = http_create_body("fail", &format!("{}/fail", mock.uri()));
    let created = alice.post(&uri, body).await.is(StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_string();

    let mut events_rx = events_tx.subscribe();
    let test_uri = format!("{uri}/{id}/test");
    let reply = alice.call(Method::POST, &test_uri, None).await;
    let result = reply.is(StatusCode::BAD_GATEWAY);
    assert_eq!(result["ok"], false);
    assert_eq!(result["status"], 500);
    let failed = drain(&mut events_rx).into_iter().find_map(|e| match e {
        SystemEvent::IntegrationTestFailed {
            id, agent_id, kind, ..
        } => Some((id, agent_id, kind)),
        _ => None,
    });
    let expected = (id, agent.id, "http".to_string());
    assert_eq!(failed, Some(expected), "IntegrationTestFailed event");
}

#[tokio::test]
async fn test_endpoint_rejects_non_http_kind() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let config = json!({ "cron": "0 8 * * *", "message": "hi", "enabled": true }).to_string();
    let int = db::create_integration(
        &pool,
        "schedule",
        "schedule",
        "morning",
        &config,
        true,
        "self_only",
        "user",
        "any-user",
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &agent.id, &int.id)
        .await
        .unwrap();

    let uri = format!("/api/v1/agents/{}/integrations/{}/test", agent.id, int.id);
    let reply = api.call(Method::POST, &uri, None).await;
    reply.code(StatusCode::BAD_REQUEST, "unsupported_kind");
}

/// PUT merges a partial config patch, and re-runs the header and tool-name
/// gates (a sibling's name collides; the row's own name does not).
#[tokio::test]
async fn put_config_patch_merges_and_rechecks_headers_and_tool_name() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "Test", None).await;
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let mut sibling = http_create_body("a", "https://example.com/a");
    sibling["tool_name"] = json!("foo_a");
    api.post(&uri, sibling).await.is(StatusCode::CREATED);
    let body = http_create_body("merge_thing", "https://example.com/api");
    let created = api.post(&uri, body).await.is(StatusCode::CREATED);
    let uri = format!("{uri}/{}", created["id"].as_str().unwrap());

    for (label, patch, status, code, merged_url) in [
        (
            "url only",
            json!({ "url": "https://example.com/v2" }),
            StatusCode::OK,
            None,
            Some("https://example.com/v2"),
        ),
        (
            "forbidden header",
            json!({ "headers": { "Cookie": "session=stolen" } }),
            StatusCode::BAD_REQUEST,
            Some("invalid_header"),
            None,
        ),
        (
            "sibling tool name",
            json!({ "tool_name": "foo_a" }),
            StatusCode::BAD_REQUEST,
            Some("invalid_tool_name"),
            None,
        ),
        (
            "own tool name",
            json!({ "tool_name": "post_thing" }),
            StatusCode::OK,
            None,
            None,
        ),
    ] {
        let mut config_patch = patch;
        config_patch["kind"] = json!("http");
        let reply = api.put(&uri, json!({ "config_patch": config_patch })).await;
        assert_eq!(reply.status, status, "{label}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{label}");
        }
        if let Some(url) = merged_url {
            let config = &reply.body["config"];
            assert_eq!(config["url"], url, "{label}");
            assert_eq!(config["method"], "POST", "{label}: preserved");
            assert_eq!(config["tool_name"], "post_thing", "{label}: preserved");
        }
    }
}

/// Deleting a watcher on any route (legacy, global, final detach) cancels its
/// in-flight poll at once via the shared runtime, not at `timeout_seconds`.
#[cfg(unix)]
#[tokio::test]
async fn watcher_delete_cancels_in_flight_poll_subprocess_on_every_route() {
    for bin in ["bash", "kill"] {
        if std::process::Command::new(bin)
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: {bin} unavailable on PATH");
            return;
        }
    }
    for route in ["legacy", "global", "attachment"] {
        let (app, pool, watcher) = crate::common::test_app_with_watcher().await;
        let api = Api::login(&app, "deleter").await;
        let agent = create_test_agent(&pool, "rest-cancel", None).await;
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("gc.pid");
        let cfg: saturn::api::integrations::WatcherConfig = serde_json::from_value(json!({
            "poll_command": format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
            "interval_seconds": 30,
            "on_fire_message": "fired",
            "timeout_seconds": 120,
            "last_errors_version": 1,
        }))
        .unwrap();
        let config = serde_json::to_value(&cfg).unwrap();
        let row = seed_attached(&pool, "watcher", &agent.id, "rest-cancel-w", config).await;
        let now = chrono::Utc::now().timestamp().to_string();
        let sql = "UPDATE integrations SET next_fire_at = ? WHERE id = ?";
        crate::common::exec(&pool, sql, &[now.as_str(), row.id.as_str()]).await;

        let mut config = saturn::config::Config::default();
        config.workspace.enabled = false;
        let sandbox = saturn::tools::sandbox::SandboxPolicy {
            enabled: false,
            allowed_roots: Vec::new(),
        };
        let (events_tx, _rx) = EventBus::channel(64);
        watcher
            .tick(
                &pool,
                &events_tx,
                &std::sync::Arc::new(config),
                &std::sync::Arc::new(sandbox),
                &crate::common::test_credential_key(),
                &crate::common::empty_interrupt_map(),
            )
            .await
            .expect("tick");

        let pid: i32 = wait_for("poll records its pid", Duration::from_secs(5), || {
            let text = std::fs::read_to_string(&pidfile).unwrap_or_default();
            async move { text.trim().parse().ok() }
        })
        .await;
        assert!(pid_alive(pid), "{route}: poll must be alive before DELETE");

        let (uri, status) = match route {
            "global" => (
                format!("/api/v1/integrations/{}", row.id),
                StatusCode::NO_CONTENT,
            ),
            "attachment" => (
                format!(
                    "/api/v1/agents/{}/integrations/{}/attachment",
                    agent.id, row.id
                ),
                StatusCode::OK,
            ),
            _ => (
                format!("/api/v1/agents/{}/integrations/{}", agent.id, row.id),
                StatusCode::NO_CONTENT,
            ),
        };
        api.delete(&uri).await.is(status);
        // Cancel aborts the task; dropping it group-kills the subprocess.
        let what = format!("{route}: DELETE cancels the in-flight poll {pid}");
        wait_until(
            &what,
            Duration::from_secs(5),
            || async move { !pid_alive(pid) },
        )
        .await;
    }
}

#[tokio::test]
async fn create_attached_integration_attaches_and_seeds_runtime_columns() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "owner", None).await;
    let new = db::NewAttachedIntegration {
        next_fire_at: Some(42),
        webhook_token: Some("tok-attached"),
        ..db::NewAttachedIntegration::by_agent("webhook", "hook", "{}", &agent.id)
    };
    let row = db::create_attached_integration(&pool, &new).await.unwrap();

    let attached = db::get_integrations_for_agent(&pool, &agent.id)
        .await
        .unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].id, row.id);
    assert_eq!(attached[0].next_fire_at, Some(42));
    let by_token = db::get_webhook_integration_by_token(&pool, "tok-attached")
        .await
        .unwrap();
    assert_eq!(by_token.map(|i| i.id), Some(row.id));
}

#[tokio::test]
async fn create_attached_integration_leaves_no_row_when_attach_fails() {
    let pool = test_pool().await;
    let new = db::NewAttachedIntegration::by_agent("http", "orphan", "{}", "no-such-agent");

    assert!(db::create_attached_integration(&pool, &new).await.is_err());
    assert!(db::list_integrations(&pool).await.unwrap().is_empty());
}
