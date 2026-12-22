//! Persisted priority tool contract, catalog installation, and curated REST visibility.
use crate::common::{create_test_agent, exec, exec_tool, scalar, test_pool, Api, ToolResultExt};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use sqlx::SqlitePool;

async fn owner(pool: &SqlitePool) -> String {
    create_test_agent(pool, "owner", None).await.id
}
async fn create(pool: &SqlitePool, agent: &str, extra: Value) -> Value {
    let mut args = json!({
        "name": "watch", "poll_command": "echo event",
        "interval_seconds": 30, "on_fire_message": "handle {stdout}",
    });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    exec_tool(pool, agent, "create_watcher", args).await.ok()
}
#[tokio::test]
async fn priority_requires_persistent_before_creation_side_effects() {
    let pool = test_pool().await;
    let agent = owner(&pool).await;
    let args = json!({
        "name": "invalid", "poll_command": "echo event",
        "interval_seconds": 30, "on_fire_message": "event", "priority": true,
        "env_credentials_to_collect": [{"name": "TOKEN", "prompt": "synthetic prompt"}],
    });
    let error = exec_tool(&pool, &agent, "create_watcher", args).await.err();
    assert!(error.contains("requires persistent: true"), "{error}");
    assert!(db::get_integrations_for_agent(&pool, &agent)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        scalar::<i64>(&pool, "SELECT COUNT(*) FROM callbacks", &[]).await,
        0
    );
}
/// Every update validates the effective (persistent, priority) pair and either
/// commits it whole or changes nothing; `list_watchers` reports the stored pair.
#[tokio::test]
async fn create_update_list_persist_priority_and_validate_effective_pair_atomically() {
    let pool = test_pool().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({})).await;
    let id = created["integration_id"].as_str().unwrap();
    let initial = integration_row(&pool, id).await.config;
    assert_eq!(
        (&initial["persistent"], &initial["priority"]),
        (&json!(false), &json!(false))
    );
    for (mut args, accepted, persistent, priority) in [
        (
            json!({"priority":true,"description":"must not commit"}),
            false,
            false,
            false,
        ),
        (json!({"persistent":true,"priority":true}), true, true, true),
        (json!({"persistent":false}), false, true, true),
        (json!({"priority":false}), true, true, false),
        (json!({"persistent":false}), true, false, false),
        (json!({"persistent":true,"priority":true}), true, true, true),
        (
            json!({"persistent":false,"priority":false}),
            true,
            false,
            false,
        ),
    ] {
        let before = integration_row(&pool, id).await.config;
        args["integration_id"] = json!(id);
        let result = exec_tool(&pool, &agent, "update_watcher", args.clone()).await;
        let after = integration_row(&pool, id).await.config;
        let outcome = match result {
            ToolResult::Error(error) => Err(error),
            other => Ok(other.ok()),
        };
        assert_eq!(outcome.is_ok(), accepted, "{args}: {outcome:?}");
        if let Err(error) = outcome {
            assert!(
                error.contains("requires persistent: true"),
                "{args}: {error}"
            );
            assert_eq!(after, before, "rejected update commits nothing: {args}");
        }
        let pair = (json!(persistent), json!(priority));
        assert_eq!(
            (after["persistent"].clone(), after["priority"].clone()),
            pair,
            "{args}"
        );
        let listed = exec_tool(&pool, &agent, "list_watchers", json!({}))
            .await
            .ok();
        let shown = &listed["watchers"][0];
        assert_eq!(
            (shown["persistent"].clone(), shown["priority"].clone()),
            pair,
            "{args}"
        );
    }
}
#[tokio::test]
async fn explicit_priority_create_round_trips_and_legacy_json_stays_normal() {
    let pool = test_pool().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({"persistent":true,"priority":true})).await;
    let cfg = fetch_config(&pool, created["integration_id"].as_str().unwrap()).await;
    assert!(cfg.priority && cfg.persistent);
    let legacy: WatcherConfig = serde_json::from_value(
        json!({"poll_command":"true","interval_seconds":30,"on_fire_message":"legacy"}),
    )
    .unwrap();
    assert!(!legacy.priority && !legacy.persistent);
}
#[tokio::test]
async fn catalog_install_defaults_to_real_receiver_priority_with_single_credential_prompt() {
    let pool = test_pool().await;
    let agent = owner(&pool).await;
    let install = json!({"slug":"telegram","name_prefix":"custom-prefix"});
    exec_tool(&pool, &agent, "install_common_integration", install)
        .await
        .ok();
    let rows = db::get_integrations_for_agent(&pool, &agent).await.unwrap();
    let watcher = rows.iter().find(|i| i.kind == "watcher").unwrap();
    assert_eq!(watcher.config["persistent"], true);
    assert_eq!(watcher.config["priority"], true);
    assert_eq!(
        watcher.config["catalog_origin"],
        json!({"slug":"telegram","watcher_delivery_version":1})
    );
    assert!(watcher.next_fire_at.is_none());
    let prompts = "SELECT COUNT(*) FROM callbacks WHERE purpose='watcher_credential'";
    assert_eq!(scalar::<i64>(&pool, prompts, &[]).await, 1);
    let http = rows.iter().find(|i| i.kind == "http").unwrap();
    assert_eq!(
        http.config["credential_lookup_name"],
        format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id)
    );
    assert!(watcher.config.to_string().contains("{{$credential}}"));
    let opt_out = json!({"integration_id":watcher.id,"priority":false});
    exec_tool(&pool, &agent, "update_watcher", opt_out)
        .await
        .ok();
    db::run_migrations(&pool).await.unwrap();
    let after = integration_row(&pool, &watcher.id).await;
    assert_eq!(after.config["priority"], false);
    assert_eq!(
        after.config["catalog_origin"],
        watcher.config["catalog_origin"]
    );
}
#[tokio::test]
async fn curated_api_detail_exposes_priority_without_credentials() {
    let (api, pool) = Api::authed().await;
    let agent = owner(&pool).await;
    let created = create(&pool, &agent, json!({"persistent":true,"priority":true})).await;
    let id = created["integration_id"].as_str().unwrap();
    let body = api.get(&format!("/api/v1/integrations/{id}")).await.ok();
    assert!(body["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|field| field == &json!(["priority", true])));
    assert!(!body.to_string().contains("credential_refs"));
}

/// Construct the exact pre-feature catalog pair, without touching a provider.
async fn legacy_pair(pool: &SqlitePool, agent: &str) -> (String, String) {
    let install = json!({"slug":"telegram", "name_prefix":"renamed-not-telegram"});
    exec_tool(pool, agent, "install_common_integration", install)
        .await
        .ok();
    let rows = db::get_integrations_for_agent(pool, agent).await.unwrap();
    let watcher = rows.iter().find(|i| i.kind == "watcher").unwrap();
    let http = rows.iter().find(|i| i.kind == "http").unwrap();
    let name = format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id);
    let user = db::create_user(pool, "synthetic-telegram-owner")
        .await
        .unwrap();
    let credential = seed_credential(pool, &user.id, &name, "synthetic-never-real-token").await;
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
    config["credential_refs"] = json!([{
        "name": "TELEGRAM_BOT_TOKEN",
        "source_credential_id": credential,
        "source_credential_name": name,
    }]);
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
    exec(pool, "DELETE FROM schema_migrations WHERE id = 30", &[]).await;
    (watcher.id.clone(), http.id.clone())
}

async fn credential_rows(pool: &SqlitePool) -> Vec<(String, Vec<u8>)> {
    sqlx::query_as("SELECT id, encrypted_value FROM credentials")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn stock_telegram_upgrade_is_once_only_and_preserves_all_unrelated_bytes_and_state() {
    let pool = test_pool().await;
    let agent = owner(&pool).await;
    let (id, http) = legacy_pair(&pool, &agent).await;
    let before = integration_row(&pool, &id).await;
    let sender_before = integration_row(&pool, &http).await;
    let credentials_before = credential_rows(&pool).await;
    db::run_migrations(&pool).await.unwrap();
    let after = integration_row(&pool, &id).await;
    let mut expected = before.config.clone();
    expected["persistent"] = json!(true);
    expected["priority"] = json!(true);
    expected["catalog_origin"] = json!({"slug":"telegram","watcher_delivery_version":1});
    assert_eq!(after.config, expected);
    let mut normalized_after = serde_json::to_value(&after).unwrap();
    normalized_after["config"] = before.config.clone();
    assert_eq!(normalized_after, serde_json::to_value(&before).unwrap());
    assert_eq!(
        serde_json::to_value(integration_row(&pool, &http).await).unwrap(),
        serde_json::to_value(sender_before).unwrap()
    );
    assert_eq!(credential_rows(&pool).await, credentials_before);
    // User opt-out after migration must survive every future restart (and a
    // defensive migration-marker replay): provenance + explicit priority pin it.
    let opt_out = json!({"integration_id":id,"priority":false,"persistent":false});
    exec_tool(&pool, &agent, "update_watcher", opt_out)
        .await
        .ok();
    let opted_out = integration_row(&pool, &id).await;
    db::run_migrations(&pool).await.unwrap();
    exec(&pool, "DELETE FROM schema_migrations WHERE id = 30", &[]).await;
    db::run_migrations(&pool).await.unwrap();
    assert_eq!(integration_row(&pool, &id).await.config, opted_out.config);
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
        let pool = test_pool().await;
        let agent = owner(&pool).await;
        let (id, http) = legacy_pair(&pool, &agent).await;
        let mut watcher = integration_row(&pool, &id).await.config;
        let mut sender = integration_row(&pool, &http).await.config;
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
                exec(&pool, "DELETE FROM credentials", &[]).await;
            }
            "missing_sender" => {
                let detach = "DELETE FROM agent_integrations WHERE integration_id=?";
                exec(&pool, detach, &[&http]).await;
                exec(&pool, "DELETE FROM integrations WHERE id=?", &[&http]).await;
            }
            "sender_credential" => {
                sender["credential_lookup_name"] = json!("watcher:other:TELEGRAM_BOT_TOKEN")
            }
            "sender_template" => sender["body_schema"] = json!({"type":"object"}),
            "sender_owner" => {
                let reown = "UPDATE integrations SET created_by_id='different-owner' WHERE id=?";
                exec(&pool, reown, &[&http]).await;
            }
            "extra_target" => {
                let other = create_test_agent(&pool, "other", None).await;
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
        let before = integration_row(&pool, &id).await;
        db::run_migrations(&pool).await.unwrap();
        let after = integration_row(&pool, &id).await;
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap(),
            "case {case}"
        );
    }
}
