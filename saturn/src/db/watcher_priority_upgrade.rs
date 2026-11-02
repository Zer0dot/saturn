//! One-time upgrade of provable stock Telegram pairs. Never infer provenance
//! from a title, decrypt a credential, reset a cursor, or rewrite custom scripts.
use crate::api::integrations::{HttpIntegrationConfig, HttpResponseMode, WatcherConfig};
use crate::tools::mcp_catalog::{find_by_slug, CatalogEntry};
use serde_json::{json, Value};
use sqlx::{Row, SqlitePool};

pub(super) async fn run(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations WHERE id = 30")
        .fetch_one(&mut *tx)
        .await?;
    if applied != 0 {
        return Ok(());
    }
    let entry = find_by_slug("telegram").expect("stock Telegram catalog entry");
    let rows = sqlx::query("SELECT id, kind, config, created_by_id FROM integrations WHERE kind IN ('watcher', 'http') AND created_by_kind = 'agent' AND scope = 'self_only'")
        .fetch_all(&mut *tx).await?;
    for watcher in rows
        .iter()
        .filter(|row| row.get::<String, _>("kind") == "watcher")
    {
        let id: String = watcher.get("id");
        let owner: String = watcher.get("created_by_id");
        let raw: String = watcher.get("config");
        let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if !is_stock_watcher(&value, &entry) {
            continue;
        }
        let Ok(cfg) = serde_json::from_value::<WatcherConfig>(value.clone()) else {
            continue;
        };
        let credential = &cfg.credential_refs[0];
        let lookup = format!("watcher:{id}:TELEGRAM_BOT_TOKEN");
        if credential.source_credential_name != lookup {
            continue;
        }
        let credential_id: Option<String> =
            sqlx::query_scalar("SELECT id FROM credentials WHERE name = ?")
                .bind(&lookup)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(credential_id) = credential_id else {
            continue;
        };
        if credential
            .source_credential_id
            .as_ref()
            .is_some_and(|id| id != &credential_id)
        {
            continue;
        }
        let targets: Vec<String> =
            sqlx::query_scalar("SELECT agent_id FROM agent_integrations WHERE integration_id = ?")
                .bind(&id)
                .fetch_all(&mut *tx)
                .await?;
        // Catalog installs attach both halves only to their creator. A later
        // re-target or shared attachment is customization, not a stock pair.
        if targets != [owner.clone()] {
            continue;
        }
        let mut paired = false;
        for http in rows.iter().filter(|row| {
            row.get::<String, _>("kind") == "http" && row.get::<String, _>("created_by_id") == owner
        }) {
            let http_raw: String = http.get("config");
            let Ok(http_value) = serde_json::from_str::<Value>(&http_raw) else {
                continue;
            };
            if !is_stock_sender(&http_value, &entry, &lookup) {
                continue;
            }
            let http_id: String = http.get("id");
            let http_targets: Vec<String> = sqlx::query_scalar(
                "SELECT agent_id FROM agent_integrations WHERE integration_id = ?",
            )
            .bind(http_id)
            .fetch_all(&mut *tx)
            .await?;
            if http_targets == targets {
                paired = true;
                break;
            }
        }
        if !paired {
            continue;
        }
        value["persistent"] = json!(true);
        value["priority"] = json!(true);
        value["catalog_origin"] = json!({"slug": "telegram", "watcher_delivery_version": 1});
        // Update only config. Runtime diagnostics, cursor, timers, credentials,
        // attachments and enabled state retain their exact stored values.
        sqlx::query("UPDATE integrations SET config = ? WHERE id = ?")
            .bind(value.to_string())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (30, ?)")
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

fn is_stock_watcher(value: &Value, entry: &CatalogEntry) -> bool {
    if value.get("priority").is_some() || value.get("catalog_origin").is_some() {
        return false;
    }
    let Ok(cfg) = serde_json::from_value::<WatcherConfig>(value.clone()) else {
        return false;
    };
    // Unknown extension fields can represent customization: fail closed.
    let known = serde_json::to_value(&cfg).expect("serialize watcher config");
    if !only_known_fields(value, &known) {
        return false;
    }
    let stock = entry.watcher.as_ref().expect("Telegram watcher");
    let (Some(mut actual_http), Some(mut stock_http)) = (cfg.http_poll, stock.http_poll.clone())
    else {
        return false;
    };
    actual_http.cursor = None;
    stock_http.cursor = None;
    cfg.poll_command == stock.poll_command
        && cfg.interval_seconds == stock.interval_seconds
        && cfg.timeout_seconds == stock.timeout_seconds
        && cfg.on_fire_message == stock.on_fire_message
        && cfg.description.as_ref() == Some(&stock.description)
        && !cfg.persistent
        && cfg.credential_refs.len() == 1
        && cfg.credential_refs[0].name == "TELEGRAM_BOT_TOKEN"
        && serde_json::to_value(actual_http).ok() == serde_json::to_value(stock_http).ok()
}

fn is_stock_sender(value: &Value, entry: &CatalogEntry, lookup: &str) -> bool {
    let Ok(cfg) = serde_json::from_value::<HttpIntegrationConfig>(value.clone()) else {
        return false;
    };
    let known = serde_json::to_value(&cfg).expect("serialize HTTP config");
    if !only_known_fields(value, &known) {
        return false;
    }
    let stock = entry.http_integration.as_ref().expect("Telegram sender");
    cfg.url == stock.url
        && cfg.method == stock.method
        && cfg.headers == stock.headers
        && cfg.body_schema == stock.body_schema
        && cfg.auth_kind == stock.auth_kind
        && cfg.tool_name == stock.tool_name
        && cfg.tool_description == stock.tool_description
        && cfg.response_mode == HttpResponseMode::Inline
        && cfg.artifact_owner_id.is_none()
        && cfg.credential_lookup_name.as_deref() == Some(lookup)
}

/// Serde ignores unknown fields at every nesting level. Compare the raw tree
/// against the serialized typed shape *before* treating a row as stock.
fn only_known_fields(raw: &Value, typed: &Value) -> bool {
    match (raw, typed) {
        (Value::Object(raw), Value::Object(typed)) => raw.iter().all(|(key, value)| {
            typed
                .get(key)
                .is_some_and(|known| only_known_fields(value, known))
        }),
        (Value::Array(raw), Value::Array(typed)) => {
            raw.len() == typed.len()
                && raw
                    .iter()
                    .zip(typed)
                    .all(|(raw, typed)| only_known_fields(raw, typed))
        }
        _ => true,
    }
}
