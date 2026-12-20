//! Persisted priority tool contract, catalog installation, and curated REST visibility.
use saturn::config::Config;
use saturn::db;
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::collections::HashMap;
use tokio::sync::broadcast;

pub(super) async fn call(pool: &SqlitePool, agent_id: &str, tool: &str, args: Value) -> ToolResult {
    let config = Config::default();
    let ctx = ToolContext {
        pool,
        agent_id,
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &broadcast::channel(32).0,
        sandbox: &Default::default(),
        protected_paths: &Default::default(),
        uploads_dir: ".",
        injected_integrations: &[],
        resolved_tiers: &config.resolve_tiers().unwrap(),
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &saturn::credentials::CredentialKey::from_secret("synthetic-test-key"),
        mcp: &saturn::mcp::McpSupervisor::new(pool.clone(), Default::default()),
        demos: Default::default(),
        mcp_namespace_map: &HashMap::new(),
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &Default::default(),
        sync_parked: &saturn::skills::sync_wait::new_parked(),
        watcher_runtime: &saturn::watcher::WatcherRuntime::new(),
    };
    execute_tool(&ctx, tool, &args).await
}

fn success(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("expected success: {error}"),
        _ => panic!("unexpected binary success"),
    }
}
fn failure(result: ToolResult) {
    match result {
        ToolResult::Error(error) => assert!(error.contains("requires persistent: true"), "{error}"),
        _ => panic!("expected validation error, got success"),
    }
}
async fn owner(pool: &SqlitePool) -> String {
    crate::common::create_test_agent(pool, "owner", None)
        .await
        .id
}
async fn create(pool: &SqlitePool, agent: &str, extra: Value) -> Value {
    let mut args = json!({"name":"watch", "poll_command":"echo event", "interval_seconds":30, "on_fire_message":"handle {stdout}"});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    success(call(pool, agent, "create_watcher", args).await)
}
#[tokio::test]
async fn priority_requires_persistent_before_creation_side_effects() {
    let pool = crate::common::test_pool().await;
    let agent = owner(&pool).await;
    failure(call(&pool,&agent,"create_watcher",json!({"name":"invalid","poll_command":"echo event","interval_seconds":30,"on_fire_message":"event", "priority":true, "env_credentials_to_collect":[{"name":"TOKEN","prompt":"synthetic prompt"}]})).await);
    assert!(db::get_integrations_for_agent(&pool, &agent)
        .await
        .unwrap()
        .is_empty());
    let callbacks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM callbacks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(callbacks, 0);
}
#[tokio::test]
async fn create_update_list_persist_priority_and_validate_effective_pair_atomically() {
    let pool = crate::common::test_pool().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({})).await;
    let id = created["integration_id"].as_str().unwrap();
    let before = db::get_integration(&pool, id).await.unwrap().unwrap();
    assert_eq!(before.config["priority"], false);
    assert_eq!(before.config["persistent"], false);
    failure(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"priority":true,"description":"must not commit"}),
        )
        .await,
    );
    assert_eq!(
        db::get_integration(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .config,
        before.config
    );
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"persistent":true,"priority":true}),
        )
        .await,
    );
    failure(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"persistent":false}),
        )
        .await,
    );
    let listed = success(call(&pool, &agent, "list_watchers", json!({})).await);
    assert_eq!(listed["watchers"][0]["priority"], true);
    assert_eq!(listed["watchers"][0]["persistent"], true);
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"priority":false}),
        )
        .await,
    );
    let normal = db::get_integration(&pool, id).await.unwrap().unwrap();
    assert_eq!(normal.config["priority"], false);
    assert_eq!(normal.config["persistent"], true);
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"persistent":false}),
        )
        .await,
    );
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"persistent":true,"priority":true}),
        )
        .await,
    );
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"persistent":false,"priority":false}),
        )
        .await,
    );
}
#[tokio::test]
async fn explicit_priority_create_round_trips_and_legacy_json_stays_normal() {
    let pool = crate::common::test_pool().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({"persistent":true,"priority":true})).await;
    let id = created["integration_id"].as_str().unwrap();
    let cfg: saturn::api::integrations::WatcherConfig = serde_json::from_value(
        db::get_integration(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .config,
    )
    .unwrap();
    assert!(cfg.priority && cfg.persistent);
    let legacy: saturn::api::integrations::WatcherConfig = serde_json::from_value(
        json!({"poll_command":"true","interval_seconds":30,"on_fire_message":"legacy"}),
    )
    .unwrap();
    assert!(!legacy.priority && !legacy.persistent);
}
#[tokio::test]
async fn catalog_install_defaults_to_real_receiver_priority_with_single_credential_prompt() {
    let pool = crate::common::test_pool().await;
    let agent = owner(&pool).await;
    success(
        call(
            &pool,
            &agent,
            "install_common_integration",
            json!({"slug":"telegram","name_prefix":"custom-prefix"}),
        )
        .await,
    );
    let rows = db::get_integrations_for_agent(&pool, &agent).await.unwrap();
    let watcher = rows.iter().find(|i| i.kind == "watcher").unwrap();
    assert_eq!(watcher.config["persistent"], true);
    assert_eq!(watcher.config["priority"], true);
    assert_eq!(
        watcher.config["catalog_origin"],
        json!({"slug":"telegram","watcher_delivery_version":1})
    );
    assert!(watcher.next_fire_at.is_none());
    let prompts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM callbacks WHERE purpose='watcher_credential'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(prompts, 1);
    let http = rows.iter().find(|i| i.kind == "http").unwrap();
    assert_eq!(
        http.config["credential_lookup_name"],
        format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id)
    );
    assert!(watcher.config.to_string().contains("{{$credential}}"));
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":watcher.id,"priority":false}),
        )
        .await,
    );
    db::run_migrations(&pool).await.unwrap();
    let after = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.config["priority"], false);
    assert_eq!(
        after.config["catalog_origin"],
        watcher.config["catalog_origin"]
    );
}
#[tokio::test]
async fn curated_api_detail_exposes_priority_without_credentials() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({"persistent":true,"priority":true})).await;
    let id = created["integration_id"].as_str().unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/integrations/{id}"))
                .header("Cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body = crate::common::body_json(response).await;
    assert!(body["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|field| field == &json!(["priority", true])));
    assert!(!body.to_string().contains("credential_refs"));
}

/// Construct the exact pre-feature catalog pair, without touching a provider.
async fn legacy_pair(pool: &SqlitePool, agent: &str) -> (String, String) {
    success(
        call(
            pool,
            agent,
            "install_common_integration",
            json!({"slug":"telegram", "name_prefix":"renamed-not-telegram"}),
        )
        .await,
    );
    let rows = db::get_integrations_for_agent(pool, agent).await.unwrap();
    let watcher = rows.iter().find(|i| i.kind == "watcher").unwrap();
    let http = rows.iter().find(|i| i.kind == "http").unwrap();
    let name = format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id);
    let user = db::create_user(pool, "synthetic-telegram-owner")
        .await
        .unwrap();
    let key = crate::common::test_credential_key();
    let credential = db::create_credential(
        pool,
        &user.id,
        &name,
        saturn::credentials::encrypt(&key, "synthetic-never-real-token"),
    )
    .await
    .unwrap();
    let mut config = watcher.config.clone();
    // Neither half of a pre-migration install had a catalog pairing marker.
    let mut sender = http.config.clone();
    sender.as_object_mut().unwrap().remove("common_install");
    db::update_integration(pool, &http.id, None, Some(&sender.to_string()), None)
        .await
        .unwrap();
    for key in [
        "priority",
        "catalog_origin",
        "credential_collection_count",
        "common_install",
    ] {
        config.as_object_mut().unwrap().remove(key);
    }
    config["persistent"] = json!(false);
    config["enabled"] = json!(false);
    config["http_poll"]["cursor"] = json!("987654");
    config["credential_refs"] = json!([{"name":"TELEGRAM_BOT_TOKEN", "source_credential_id":credential.id,"source_credential_name":name}]);
    config["last_polled_at"] = json!(123);
    config["last_errors"] = json!(["safe diagnostic"]);
    config["last_poll_outcome"] = json!("no_fire");
    db::update_integration(
        pool,
        &watcher.id,
        Some("arbitrary renamed title"),
        Some(&config.to_string()),
        None,
    )
    .await
    .unwrap();
    db::set_integration_next_fire_at(pool, &watcher.id, 9_999_999_999)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = 30")
        .execute(pool)
        .await
        .unwrap();
    (watcher.id.clone(), http.id.clone())
}

#[tokio::test]
async fn stock_telegram_upgrade_is_once_only_and_preserves_all_unrelated_bytes_and_state() {
    let pool = crate::common::test_pool().await;
    let agent = owner(&pool).await;
    let (id, http) = legacy_pair(&pool, &agent).await;
    let before = db::get_integration(&pool, &id).await.unwrap().unwrap();
    let sender_before = db::get_integration(&pool, &http).await.unwrap().unwrap();
    let credentials_before: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT id, encrypted_value FROM credentials")
            .fetch_all(&pool)
            .await
            .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let after = db::get_integration(&pool, &id).await.unwrap().unwrap();
    let mut expected = before.config.clone();
    expected["persistent"] = json!(true);
    expected["priority"] = json!(true);
    expected["catalog_origin"] = json!({"slug":"telegram","watcher_delivery_version":1});
    assert_eq!(after.config, expected);
    let mut normalized_after = serde_json::to_value(&after).unwrap();
    normalized_after["config"] = before.config.clone();
    assert_eq!(normalized_after, serde_json::to_value(&before).unwrap());
    assert_eq!(
        serde_json::to_value(db::get_integration(&pool, &http).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(sender_before).unwrap()
    );
    let credentials_after: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT id, encrypted_value FROM credentials")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(credentials_after, credentials_before);
    // User opt-out after migration must survive every future restart (and a
    // defensive migration-marker replay): provenance + explicit priority pin it.
    success(
        call(
            &pool,
            &agent,
            "update_watcher",
            json!({"integration_id":id,"priority":false,"persistent":false}),
        )
        .await,
    );
    let opted_out = db::get_integration(&pool, &id).await.unwrap().unwrap();
    db::run_migrations(&pool).await.unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = 30")
        .execute(&pool)
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    assert_eq!(
        db::get_integration(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .config,
        opted_out.config
    );
}

#[tokio::test]
async fn telegram_upgrade_leaves_custom_unprovable_and_explicit_opt_out_watchers_unchanged() {
    for case in [
        "shell",
        "post_process",
        "request",
        "on_fire",
        "description",
        "extension",
        "http_poll_extension",
        "request_extension",
        "ack_extension",
        "credential_ref_extension",
        "explicit_false",
        "already_marked",
        "persistent_override",
        "credential_id",
        "credential_name",
        "missing_credential",
        "missing_sender",
        "sender_credential",
        "sender_template",
        "sender_owner",
        "extra_target",
    ] {
        let pool = crate::common::test_pool().await;
        let agent = owner(&pool).await;
        let (id, http) = legacy_pair(&pool, &agent).await;
        let mut watcher = db::get_integration(&pool, &id)
            .await
            .unwrap()
            .unwrap()
            .config;
        let mut sender = db::get_integration(&pool, &http)
            .await
            .unwrap()
            .unwrap()
            .config;
        match case {
            "shell" => {
                watcher["http_poll"] = Value::Null;
                watcher["poll_command"] = json!("echo custom");
            }
            "post_process" => watcher["http_poll"]["post_process"] = json!("custom parser"),
            "request" => {
                watcher["http_poll"]["request"]["url"] = json!("https://example.test/events")
            }
            "on_fire" => watcher["on_fire_message"] = json!("custom handling"),
            "description" => watcher["description"] = json!("custom description"),
            "extension" => watcher["custom_mode"] = json!(true),
            "http_poll_extension" => watcher["http_poll"]["custom_mode"] = json!(true),
            "request_extension" => watcher["http_poll"]["request"]["custom_mode"] = json!(true),
            "ack_extension" => watcher["http_poll"]["ack_request"]["custom_mode"] = json!(true),
            "credential_ref_extension" => {
                watcher["credential_refs"][0]["custom_mode"] = json!(true)
            }
            "explicit_false" => watcher["priority"] = json!(false),
            "already_marked" => {
                watcher["catalog_origin"] = json!({"slug":"telegram","watcher_delivery_version":1})
            }
            "persistent_override" => watcher["persistent"] = json!(true),
            "credential_id" => {
                watcher["credential_refs"][0]["source_credential_id"] = json!("unrelated")
            }
            "credential_name" => {
                watcher["credential_refs"][0]["source_credential_name"] =
                    json!("watcher:other:TELEGRAM_BOT_TOKEN")
            }
            "missing_credential" => {
                sqlx::query("DELETE FROM credentials")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            "missing_sender" => {
                sqlx::query("DELETE FROM agent_integrations WHERE integration_id=?")
                    .bind(&http)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("DELETE FROM integrations WHERE id=?")
                    .bind(&http)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            "sender_credential" => {
                sender["credential_lookup_name"] = json!("watcher:other:TELEGRAM_BOT_TOKEN")
            }
            "sender_template" => sender["body_schema"] = json!({"type":"object"}),
            "sender_owner" => {
                sqlx::query("UPDATE integrations SET created_by_id='different-owner' WHERE id=?")
                    .bind(&http)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            "extra_target" => {
                let other = crate::common::create_test_agent(&pool, "other", None).await;
                db::create_agent_integration(&pool, &other.id, &id)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        db::update_integration(&pool, &id, None, Some(&watcher.to_string()), None)
            .await
            .unwrap();
        if case != "missing_sender" {
            db::update_integration(&pool, &http, None, Some(&sender.to_string()), None)
                .await
                .unwrap();
        }
        let before = db::get_integration(&pool, &id).await.unwrap().unwrap();
        db::run_migrations(&pool).await.unwrap();
        let after = db::get_integration(&pool, &id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap(),
            "case {case}"
        );
    }
}
