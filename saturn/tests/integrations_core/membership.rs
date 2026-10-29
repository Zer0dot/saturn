use crate::common::{
    body_json, create_test_agent, get_req, make_test_cookie, req, test_app_authed,
};
use axum::http::{Method, StatusCode};
use saturn::db;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn seed(
    pool: &sqlx::SqlitePool,
    kind: &str,
    owner: &str,
    title: &str,
    config: Value,
) -> db::Integration {
    db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config.to_string(),
        true,
        "self_only",
        "agent",
        owner,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn complete_inventory_is_redacted_and_includes_orphans_and_terminated_associations() {
    let (app, pool, _) = test_app_authed().await;
    let cookie = make_test_cookie(&app, "inventory").await.unwrap();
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
    sqlx::query("UPDATE agents SET status='terminated' WHERE id=?")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(get_req("/api/v1/integrations", &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value = body_json(response).await;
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
    let (app, pool, _) = test_app_authed().await;
    let cookie = make_test_cookie(&app, "membership").await.unwrap();
    let a = create_test_agent(&pool, "A", None).await;
    let b = create_test_agent(&pool, "B", None).await;
    let row = seed(
        &pool,
        "http",
        &a.id,
        "HTTP",
        json!({"tool_name":"membership_http"}),
    )
    .await;
    db::create_agent_integration(&pool, &a.id, &row.id)
        .await
        .unwrap();
    let attach = format!("/api/v1/agents/{}/integrations/{}/attach", b.id, row.id);
    for status in ["connected", "already_connected"] {
        let response = app
            .clone()
            .oneshot(req(Method::POST, &attach, &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["status"], status);
    }
    let collide = seed(
        &pool,
        "http",
        &a.id,
        "collision",
        json!({"tool_name":"membership_http"}),
    )
    .await;
    let response = app
        .clone()
        .oneshot(req(
            Method::POST,
            &format!("/api/v1/agents/{}/integrations/{}/attach", b.id, collide.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detach = format!("/api/v1/agents/{}/integrations/{}/attachment", b.id, row.id);
    let response = app
        .clone()
        .oneshot(req(Method::DELETE, &detach, &cookie))
        .await
        .unwrap();
    assert_eq!(body_json(response).await["status"], "detached");
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_some());
    assert_eq!(
        db::get_agents_for_integration(&pool, &row.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let response = app
        .clone()
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/agents/{}/integrations/{}/attachment", a.id, row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(body_json(response).await["status"], "deleted");
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_none());
}

#[tokio::test]
async fn attach_rejects_dead_forks_private_artifact_nonowners_and_unsupported_watchers() {
    let (app, pool, _) = test_app_authed().await;
    let cookie = make_test_cookie(&app, "targets").await.unwrap();
    let owner = create_test_agent(&pool, "owner", None).await;
    let other = create_test_agent(&pool, "other", None).await;
    let row = seed(&pool, "http", &owner.id, "artifact", json!({"tool_name":"private_capture", "response_mode":"private_artifact", "artifact_owner_id":owner.id})).await;
    let url = format!("/api/v1/agents/{}/integrations/{}/attach", other.id, row.id);
    assert_eq!(
        app.clone()
            .oneshot(req(Method::POST, &url, &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let watcher = seed(&pool, "watcher", &owner.id, "watcher", json!({})).await;
    let url = format!(
        "/api/v1/agents/{}/integrations/{}/attach",
        other.id, watcher.id
    );
    assert_eq!(
        app.clone()
            .oneshot(req(Method::POST, &url, &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE agents SET status='terminated' WHERE id=?")
        .bind(&other.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(req(Method::POST, &url, &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE agents SET status='idle', ephemeral_parent_id=? WHERE id=?")
        .bind(&owner.id)
        .bind(&other.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(req(Method::POST, &url, &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(db::get_agents_for_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn canvas_delete_and_membership_mutations_require_auth_and_trusted_origin() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "protected", None).await;
    let row = seed(&pool, "schedule", &agent.id, "protected", json!({})).await;
    db::create_agent_integration(&pool, &agent.id, &row.id)
        .await
        .unwrap();
    for (method, path) in [
        (Method::GET, "/api/v1/integrations".into()),
        (Method::GET, format!("/api/v1/integrations/{}", row.id)),
        (Method::DELETE, format!("/api/v1/integrations/{}", row.id)),
        (
            Method::POST,
            format!("/api/v1/agents/{}/integrations/{}/attach", agent.id, row.id),
        ),
        (
            Method::DELETE,
            format!(
                "/api/v1/agents/{}/integrations/{}/attachment",
                agent.id, row.id
            ),
        ),
    ] {
        let unauth = app
            .clone()
            .oneshot(req(method.clone(), &path, ""))
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        if method != Method::GET {
            let mut hostile = req(method, &path, &cookie);
            hostile
                .headers_mut()
                .insert("Origin", "https://untrusted.invalid".parse().unwrap());
            assert_eq!(
                app.clone().oneshot(hostile).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    assert!(db::get_integration(&pool, &row.id).await.unwrap().is_some());
    assert_eq!(
        db::get_agents_for_integration(&pool, &row.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn global_delete_removes_all_attachments_and_reaps_only_unreferenced_credentials() {
    let (app, pool, cookie) = test_app_authed().await;
    let a = create_test_agent(&pool, "A", None).await;
    let b = create_test_agent(&pool, "B", None).await;
    let user = db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap();
    let credential = db::create_credential(&pool, &user.id, "shared-test", vec![1, 2, 3])
        .await
        .unwrap();
    let row = seed(
        &pool,
        "http",
        &a.id,
        "shared",
        json!({"credential_lookup_name":"shared-test"}),
    )
    .await;
    let sibling = seed(
        &pool,
        "watcher",
        &a.id,
        "sibling",
        json!({"credential_refs":[{"source_credential_id":credential.id}]}),
    )
    .await;
    for id in [&a.id, &b.id] {
        db::create_agent_integration(&pool, id, &row.id)
            .await
            .unwrap();
    }
    let response = app
        .clone()
        .oneshot(req(
            Method::DELETE,
            &format!("/api/v1/integrations/{}", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(db::get_agents_for_integration(&pool, &row.id)
        .await
        .unwrap()
        .is_empty());
    assert!(db::get_credential(&pool, &credential.id)
        .await
        .unwrap()
        .is_some());
    // Orphan definitions are deletable without a fabricated agent context.
    assert_eq!(
        app.clone()
            .oneshot(req(
                Method::DELETE,
                &format!("/api/v1/integrations/{}", sibling.id),
                &cookie
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(db::get_credential(&pool, &credential.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn curated_orphan_details_cover_all_five_kinds_without_config_or_secret_dumps() {
    let (app, pool, cookie) = test_app_authed().await;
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
        assert_eq!(
            app.clone()
                .oneshot(get_req(&uri, ""))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app.clone().oneshot(get_req(&uri, &cookie)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let detail = body_json(response).await;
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
        if kind == "schedule" {
            assert!(text.contains("Read only schedule instructions"));
        }
        if kind == "webhook" {
            assert!(text.contains("Read only webhook context"));
        }
        if kind == "mcp" {
            assert!(text.contains("safe_tool"));
        }
        assert!(
            db::get_agents_for_integration(&pool, &row.id)
                .await
                .unwrap()
                .is_empty(),
            "reading must never create hidden associations"
        );
    }
}

#[tokio::test]
async fn unresolved_credential_reference_withholds_freeform_detail_and_old_diagnostics() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "withheld", None).await;
    let row = seed(&pool, "watcher", &agent.id, "withheld", json!({
        "poll_command":"echo UNRESOLVED_SENTINEL", "credential_refs":[{"source_credential_id":"missing-credential"}], "last_errors_version":0,
        "last_errors":["OLD_ERROR_SENTINEL"], "last_poll_output":"OLD_OUTPUT_SENTINEL"
    })).await;
    let response = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/integrations/{}", row.id),
            &cookie,
        ))
        .await
        .unwrap();
    let detail = body_json(response).await;
    assert_eq!(detail["content_withheld"], true);
    assert!(!detail.to_string().contains("SENTINEL"));
}

#[tokio::test]
async fn attach_publishes_one_committed_membership_invalidation_without_secrets() {
    use saturn::events::{IntegrationActor, SystemEvent};
    let (app, pool, events) = crate::common::test_app_with_events().await;
    let cookie = make_test_cookie(&app, "operator").await.unwrap();
    let owner = create_test_agent(&pool, "Owner", None).await;
    let target = create_test_agent(&pool, "Target", None).await;
    let integration = seed(
        &pool,
        "http",
        &owner.id,
        "Shared HTTP",
        json!({
            "tool_name":"test_membership", "headers":{"X-Secret":"DO_NOT_BROADCAST"},
        }),
    )
    .await;
    let mut first = events.subscribe();
    let mut second = events.subscribe();
    let endpoint = format!(
        "/api/v1/agents/{}/integrations/{}/attach",
        target.id, integration.id
    );
    let response = app
        .clone()
        .oneshot(req(Method::POST, &endpoint, &cookie))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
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
    let response = app
        .oneshot(req(Method::POST, &endpoint, &cookie))
        .await
        .unwrap();
    assert_eq!(body_json(response).await["status"], "already_connected");
    assert!(first.try_recv().is_err());
    assert!(second.try_recv().is_err());
}
