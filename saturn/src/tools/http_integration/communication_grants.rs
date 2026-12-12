//! Operator-owned destination consent; ordinary integration updates cannot grant it.

use super::effect::{canonical_communication_sender, config_digest};
use crate::db::{self, Integration};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GrantError {
    InvalidTarget,
    Storage,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) revision: [u8; 16],
    pub(super) credential_digest: [u8; 32],
    config_digest: [u8; 32],
}

fn key(id: &str) -> Result<String, GrantError> {
    let uuid = Uuid::parse_str(id).map_err(|_| GrantError::InvalidTarget)?;
    if uuid.to_string() != id {
        return Err(GrantError::InvalidTarget);
    }
    Ok(format!("approval_communication_destination:{id}"))
}

pub(super) async fn attached(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<bool, GrantError> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM agent_integrations WHERE agent_id = ? AND integration_id = ?)")
        .bind(agent_id)
        .bind(integration_id)
        .fetch_one(pool)
        .await
        .map_err(|_| GrantError::Storage)
}

pub(super) async fn load(
    pool: &SqlitePool,
    node: &Integration,
) -> Result<Option<Grant>, GrantError> {
    let key = key(&node.id)?;
    let Some(raw) = db::get_setting(pool, &key)
        .await
        .map_err(|_| GrantError::Storage)?
    else {
        return Ok(None);
    };
    let grant: Grant = serde_json::from_str(&raw).map_err(|_| GrantError::Storage)?;
    Ok((Some(grant.config_digest) == config_digest(node)).then_some(grant))
}

async fn current(pool: &SqlitePool, id: &str) -> Result<Integration, GrantError> {
    let node = db::get_integration(pool, id)
        .await
        .map_err(|_| GrantError::Storage)?
        .ok_or(GrantError::InvalidTarget)?;
    let (operation, watcher_id) =
        canonical_communication_sender(&node).ok_or(GrantError::InvalidTarget)?;
    let watcher = db::get_integration(pool, watcher_id)
        .await
        .map_err(|_| GrantError::Storage)?
        .ok_or(GrantError::InvalidTarget)?;
    if node.created_by_kind != "agent"
        || node.created_by_id != watcher.created_by_id
        || crate::watcher::communication::poll_operation(&watcher) != Some(operation.id)
    {
        return Err(GrantError::InvalidTarget);
    }
    Ok(node)
}

pub(crate) async fn get(pool: &SqlitePool, id: &str) -> Result<bool, GrantError> {
    key(id)?;
    let _lock = super::artifact::lock_policy(id).await;
    let node = current(pool, id).await?;
    let Some(grant) = load(pool, &node).await? else {
        return Ok(false);
    };
    Ok(credential_digest(pool, &node).await? == Some(grant.credential_digest))
}

pub(crate) async fn put(pool: &SqlitePool, id: &str) -> Result<(), GrantError> {
    let key = key(id)?;
    let _lock = super::artifact::lock_policy(id).await;
    let node = current(pool, id).await?;
    let grant = Grant {
        revision: Uuid::new_v4().into_bytes(),
        credential_digest: credential_digest(pool, &node)
            .await?
            .ok_or(GrantError::InvalidTarget)?,
        config_digest: config_digest(&node).ok_or(GrantError::InvalidTarget)?,
    };
    db::set_setting(
        pool,
        &key,
        &serde_json::to_string(&grant).map_err(|_| GrantError::Storage)?,
    )
    .await
    .map_err(|_| GrantError::Storage)
}

pub(crate) async fn delete(pool: &SqlitePool, id: &str) -> Result<(), GrantError> {
    let key = key(id)?;
    let _lock = super::artifact::lock_policy(id).await;
    db::delete_setting(pool, &key)
        .await
        .map_err(|_| GrantError::Storage)
}

pub(super) async fn credential_digest(
    pool: &SqlitePool,
    node: &Integration,
) -> Result<Option<[u8; 32]>, GrantError> {
    let lookup = node.config["credential_lookup_name"]
        .as_str()
        .ok_or(GrantError::InvalidTarget)?;
    let ciphertext = db::get_encrypted_credential_by_name(pool, lookup)
        .await
        .map_err(|_| GrantError::Storage)?;
    Ok(ciphertext.map(|blob| Sha256::digest(blob).into()))
}

#[cfg(test)]
pub(crate) async fn fixture(pool: &SqlitePool, agent: &str, tool: &str) -> (Integration, String) {
    fixture_for(pool, agent, tool, false).await
}

#[cfg(test)]
pub(crate) async fn fixture_for(
    pool: &SqlitePool,
    agent: &str,
    tool: &str,
    alternate: bool,
) -> (Integration, String) {
    let (slug, env, poll, send) = if alternate {
        (
            "fixture",
            "FIXTURE_KEY",
            "https://inbox.example.invalid/{{$credential}}/poll",
            "https://inbox.example.invalid/{{$credential}}/post",
        )
    } else {
        (
            "telegram",
            "TELEGRAM_BOT_TOKEN",
            crate::tools::mcp_catalog::TELEGRAM_GET_UPDATES,
            crate::tools::mcp_catalog::communication::SEND_URL,
        )
    };
    use serde_json::json;
    let user = db::create_user(pool, "Fixture credential owner")
        .await
        .unwrap();
    let watcher = db::create_integration(
        pool,
        "watcher",
        "watcher",
        "Fixture poll",
        "{}",
        false,
        "self_only",
        "agent",
        agent,
    )
    .await
    .unwrap();
    let lookup = format!("watcher:{}:{env}", watcher.id);
    let cfg = json!({
        "catalog_origin": {"slug":slug, "watcher_delivery_version":1},
        "poll_command":"", "on_fire_message":"{stdout}", "interval_seconds":0,
        "credential_refs":[{"name":env,"source_credential_name":lookup}],
        "http_poll": {"request":{"url":poll}, "post_process":""},
    });
    sqlx::query("UPDATE integrations SET config = ? WHERE id = ?")
        .bind(cfg.to_string())
        .bind(&watcher.id)
        .execute(pool)
        .await
        .unwrap();
    let credential = db::create_credential(
        pool,
        &user.id,
        &lookup,
        b"fictional-encrypted-generation".to_vec(),
    )
    .await
    .unwrap();
    let mut cfg = super::effect::tests::config();
    cfg["credential_lookup_name"] = json!(lookup);
    cfg["url"] = json!(send);
    cfg["tool_name"] = json!(tool);
    let sender = db::create_integration(
        pool,
        "http",
        "http",
        "Fixture send",
        &cfg.to_string(),
        false,
        "self_only",
        "agent",
        agent,
    )
    .await
    .unwrap();
    db::create_agent_integration(pool, agent, &sender.id)
        .await
        .unwrap();
    (sender, credential.id)
}
