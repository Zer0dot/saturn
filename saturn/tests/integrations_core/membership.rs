use crate::common::{create_test_agent, exec, test_app, test_app_with_events, Api};
use axum::http::{Method, StatusCode};
use saturn::db;
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// Unattached `kind` row created by agent `owner`.
async fn seed(
    pool: &SqlitePool,
    kind: &str,
    owner: &str,
    title: &str,
    config: Value,
) -> db::Integration {
    let config = config.to_string();
    db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config,
        true,
        "self_only",
        "agent",
        owner,
    )
    .await
    .unwrap()
}

async fn holders(pool: &SqlitePool, id: &str) -> usize {
    db::get_agents_for_integration(pool, id)
        .await
        .unwrap()
        .len()
}

fn attach_uri(agent: &str, id: &str) -> String {
    format!("/api/v1/agents/{agent}/integrations/{id}/attach")
}

fn attachment_uri(agent: &str, id: &str) -> String {
    format!("/api/v1/agents/{agent}/integrations/{id}/attachment")
}

#[tokio::test]
async fn complete_inventory_is_redacted_and_includes_orphans_and_terminated_associations() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "inventory").await;
    let agent = create_test_agent(&pool, "attached", None).await;
    for kind in ["http", "mcp", "schedule", "webhook", "watcher"] {
        let row = seed(&pool, kind, &agent.id, kind, json!({
            "url":"https://secret.invalid/token", "headers":{"X-Token":"HEADER_SECRET"},
            "shared_secret":"WEBHOOK_SECRET", "poll_command":"TOKEN=COMMAND_SECRET", "last_poll_output":"OUTPUT_SECRET",
            "last_errors":["ERROR_SECRET"], "credential_refs":[{"source_credential_name":"CREDENTIAL_SECRET"}],
            "enabled":true,"interval_seconds":30,"last_poll_outcome":"no_fire", "cron":"* * * * * *"
        })).await;
        if kind != "mcp" {
            db::create_agent_integration(&pool, &agent.id, &row.id)
                .await
                .unwrap();
        }
    }
    let sql = "UPDATE agents SET status='terminated' WHERE id=?";
    exec(&pool, sql, &[&agent.id]).await;
    let value = api.get("/api/v1/integrations").await.ok();
    assert_eq!(value.as_array().unwrap().len(), 5);
    let serialized = value.to_string();
    for secret in [
        "secret.invalid",
        "HEADER_SECRET",
        "WEBHOOK_SECRET",
        "COMMAND_SECRET",
        "OUTPUT_SECRET",
        "ERROR_SECRET",
        "CREDENTIAL_SECRET",
    ] {
        assert!(!serialized.contains(secret), "inventory leaked {secret}");
    }
    for row in value.as_array().unwrap() {
        let expected = if row["kind"] == "mcp" {
            json!([])
        } else {
            json!([agent.id])
        };
        assert_eq!(row["agents"], expected);
    }
}

#[tokio::test]
async fn membership_is_idempotent_collision_checked_and_truthful_about_final_deletion() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "membership").await;
    let a = create_test_agent(&pool, "A", None).await;
    let b = create_test_agent(&pool, "B", None).await;
    let tool = json!({"tool_name":"membership_http"});
    let row = seed(&pool, "http", &a.id, "HTTP", tool.clone()).await;
    db::create_agent_integration(&pool, &a.id, &row.id)
        .await
        .unwrap();
    for status in ["connected", "already_connected"] {
        let reply = api
            .call(Method::POST, &attach_uri(&b.id, &row.id), None)
            .await;
        assert_eq!(reply.ok()["status"], status);
    }
    let collide = seed(&pool, "http", &a.id, "collision", tool).await;
    let reply = api
        .call(Method::POST, &attach_uri(&b.id, &collide.id), None)
        .await;
    reply.is(StatusCode::BAD_REQUEST);
    let detached = api.delete(&attachment_uri(&b.id, &row.id)).await.body;
    assert_eq!(detached["status"], "detached");
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_some());
    assert_eq!(holders(&pool, &row.id).await, 1);
    let deleted = api.delete(&attachment_uri(&a.id, &row.id)).await.body;
    assert_eq!(deleted["status"], "deleted");
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_none());
}

#[tokio::test]
async fn attach_rejects_dead_forks_private_artifact_nonowners_and_unsupported_watchers() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "targets").await;
    let owner = create_test_agent(&pool, "owner", None).await;
    let other = create_test_agent(&pool, "other", None).await;
    let artifact = json!({
        "tool_name": "private_capture",
        "response_mode": "private_artifact",
        "artifact_owner_id": owner.id,
    });
    let row = seed(&pool, "http", &owner.id, "artifact", artifact).await;
    let url = attach_uri(&other.id, &row.id);
    api.call(Method::POST, &url, None)
        .await
        .is(StatusCode::FORBIDDEN);
    let watcher = seed(&pool, "watcher", &owner.id, "watcher", json!({})).await;
    let url = attach_uri(&other.id, &watcher.id);
    let terminate = "UPDATE agents SET status='terminated' WHERE id=?";
    let fork = "UPDATE agents SET status='idle', ephemeral_parent_id=? WHERE id=?";
    for (label, setup, code) in [
        ("unsupported watcher", None, "cannot_attach"),
        (
            "terminated target",
            Some((terminate, vec![other.id.as_str()])),
            "agent_terminated",
        ),
        (
            "fork target",
            Some((fork, vec![owner.id.as_str(), other.id.as_str()])),
            "agent_is_ephemeral_fork",
        ),
    ] {
        if let Some((sql, binds)) = setup {
            exec(&pool, sql, &binds).await;
        }
        let reply = api.call(Method::POST, &url, None).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{label}");
        assert_eq!(reply.body["code"], code, "{label}");
    }
    assert_eq!(holders(&pool, &watcher.id).await, 0);
}

#[tokio::test]
async fn canvas_delete_and_membership_mutations_require_auth_and_trusted_origin() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "protected", None).await;
    let row = seed(&pool, "schedule", &agent.id, "protected", json!({})).await;
    db::create_agent_integration(&pool, &agent.id, &row.id)
        .await
        .unwrap();
    for (method, path) in [
        (Method::GET, "/api/v1/integrations".into()),
        (Method::GET, format!("/api/v1/integrations/{}", row.id)),
        (Method::DELETE, format!("/api/v1/integrations/{}", row.id)),
        (Method::POST, attach_uri(&agent.id, &row.id)),
        (Method::DELETE, attachment_uri(&agent.id, &row.id)),
    ] {
        let unauth = Api::anon(&app).call(method.clone(), &path, None).await;
        assert_eq!(unauth.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        if method != Method::GET {
            let mut hostile = crate::common::req(method.clone(), &path, &api.cookie);
            let origin = "https://untrusted.invalid".parse().unwrap();
            hostile.headers_mut().insert("Origin", origin);
            let reply = api.send(hostile).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_some());
    assert_eq!(holders(&pool, &row.id).await, 1);
}

#[tokio::test]
async fn global_delete_removes_all_attachments_and_reaps_only_unreferenced_credentials() {
    let (api, pool) = Api::authed().await;
    let a = create_test_agent(&pool, "A", None).await;
    let b = create_test_agent(&pool, "B", None).await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let credential = db::create_credential(&pool, &user.id, "shared-test", vec![1, 2, 3])
        .await
        .unwrap();
    let lookup = json!({"credential_lookup_name":"shared-test"});
    let row = seed(&pool, "http", &a.id, "shared", lookup).await;
    let refs = json!({"credential_refs":[{"source_credential_id":credential.id}]});
    let sibling = seed(&pool, "watcher", &a.id, "sibling", refs).await;
    for id in [&a.id, &b.id] {
        db::create_agent_integration(&pool, id, &row.id)
            .await
            .unwrap();
    }
    let uri = format!("/api/v1/integrations/{}", row.id);
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    assert_eq!(holders(&pool, &row.id).await, 0);
    let kept = db::get_credential(&pool, &credential.id).await.unwrap();
    assert!(kept.is_some(), "the sibling still references it");
    // Orphan definitions are deletable without a fabricated agent context.
    let uri = format!("/api/v1/integrations/{}", sibling.id);
    api.delete(&uri).await.is(StatusCode::NO_CONTENT);
    let reaped = db::get_credential(&pool, &credential.id).await.unwrap();
    assert!(reaped.is_none());
}

#[tokio::test]
async fn curated_orphan_details_cover_all_five_kinds_without_config_or_secret_dumps() {
    let (app, pool) = test_app().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "detail creator", None).await;
    for kind in ["http", "mcp", "schedule", "watcher", "webhook"] {
        let row = seed(&pool, kind, &agent.id, kind, json!({
            "url":"https://capability.invalid/WEBHOOK_URL_SENTINEL", "headers":{"Authorization":"HEADERS_SENTINEL"},
            "env":{"CLIENT_SECRET":"PLAINTEXT_SENTINEL"},
            "method":"GET", "tool_name":"detail_tool", "tool_description":"Detail proof",
            "server_kind":"stdio", "command":"echo PLAINTEXT_SENTINEL", "args":["--api-key", "ARG_SENTINEL"],
            "available_tools":["safe_tool"], "message":"Read only schedule instructions", "cron":"0 0 9 * * *",
            "context_prefix":"Read only webhook context", "poll_command":"echo Authorization: Bearer POLL_SENTINEL",
            "on_fire_message":"Read only watcher prompt", "last_errors_version":1,
            "last_poll_output":"Bearer OUTPUT_SENTINEL", "last_errors":[{"message":"Client-Secret=ERROR_SENTINEL"}],
            "unknown_blob":{"value":"UNKNOWN_BLOB_SENTINEL"}, "auth_kind":"none"
        })).await;
        let uri = format!("/api/v1/integrations/{}", row.id);
        let anon = Api::anon(&app).get(&uri).await;
        assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{kind}");
        let detail = api.get(&uri).await.ok();
        assert_eq!(detail["kind"], kind);
        assert_eq!(detail["content_withheld"], false);
        let text = detail.to_string();
        for sentinel in [
            "WEBHOOK_URL_SENTINEL",
            "HEADERS_SENTINEL",
            "PLAINTEXT_SENTINEL",
            "ARG_SENTINEL",
            "POLL_SENTINEL",
            "OUTPUT_SENTINEL",
            "ERROR_SENTINEL",
            "UNKNOWN_BLOB_SENTINEL",
        ] {
            assert!(!text.contains(sentinel), "{kind} leaked {sentinel}");
        }
        let shown = match kind {
            "schedule" => Some("Read only schedule instructions"),
            "webhook" => Some("Read only webhook context"),
            "mcp" => Some("safe_tool"),
            _ => None,
        };
        if let Some(shown) = shown {
            assert!(text.contains(shown), "{kind} must show {shown}");
        }
        assert_eq!(
            holders(&pool, &row.id).await,
            0,
            "reading must never create hidden associations"
        );
    }
}

#[tokio::test]
async fn unresolved_credential_reference_withholds_freeform_detail_and_old_diagnostics() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "withheld", None).await;
    let row = seed(&pool, "watcher", &agent.id, "withheld", json!({
        "poll_command":"echo UNRESOLVED_SENTINEL", "credential_refs":[{"source_credential_id":"missing-credential"}], "last_errors_version":0,
        "last_errors":["OLD_ERROR_SENTINEL"], "last_poll_output":"OLD_OUTPUT_SENTINEL"
    })).await;
    let detail = api
        .get(&format!("/api/v1/integrations/{}", row.id))
        .await
        .body;
    assert_eq!(detail["content_withheld"], true);
    assert!(!detail.to_string().contains("SENTINEL"));
}

#[tokio::test]
async fn attach_publishes_one_committed_membership_invalidation_without_secrets() {
    use saturn::events::{IntegrationActor, SystemEvent};
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "operator").await;
    let owner = create_test_agent(&pool, "Owner", None).await;
    let target = create_test_agent(&pool, "Target", None).await;
    let config = json!({
        "tool_name":"test_membership", "headers":{"X-Secret":"DO_NOT_BROADCAST"},
    });
    let integration = seed(&pool, "http", &owner.id, "Shared HTTP", config).await;
    let mut first = events.subscribe();
    let mut second = events.subscribe();
    let endpoint = attach_uri(&target.id, &integration.id);
    api.call(Method::POST, &endpoint, None).await.ok();
    let user = db::get_user_by_name(&pool, "operator")
        .await
        .unwrap()
        .unwrap();
    for receiver in [&mut first, &mut second] {
        let event = receiver.try_recv().expect("membership invalidation");
        assert_eq!(event.event_name(), "integration.updated");
        assert!(
            matches!(&event, SystemEvent::IntegrationUpdated { by:IntegrationActor::User(id), .. } if id == &user.id)
        );
        let payload = serde_json::to_value(event).unwrap();
        assert_eq!(payload["agent_id"], target.id);
        assert_eq!(payload["id"], integration.id);
        assert_eq!(payload["kind"], "http");
        assert_eq!(payload["fields_changed"], json!(["attachments"]));
        assert!(!payload.to_string().contains("DO_NOT_BROADCAST"));
    }
    assert_eq!(
        db::get_integrations_for_agent(&pool, &target.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let again = api.call(Method::POST, &endpoint, None).await.body;
    assert_eq!(again["status"], "already_connected");
    assert!(first.try_recv().is_err());
    assert!(second.try_recv().is_err());
}
