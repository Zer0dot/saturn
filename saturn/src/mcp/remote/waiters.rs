//! One pending connection notice per persistent agent and remote integration.

use sqlx::{Executor, Sqlite, SqliteConnection, SqlitePool};

use crate::db::{self, Message, MessageSender, MessageType, Urgency};

use super::status;

const REACH: &str = "
    FROM agents a
    JOIN agent_integrations ai ON ai.agent_id = a.id
    WHERE a.status != 'terminated' AND a.ephemeral_parent_id IS NULL
      AND ai.integration_id = ?1";

const HAS_WAITER: &str = "AND EXISTS (SELECT 1 FROM mcp_authorization_waiters w
    WHERE w.integration_id = ai.integration_id AND w.agent_id = a.id)";

pub(super) async fn has_reachable_waiter(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 {REACH} {HAS_WAITER})"))
        .bind(integration_id)
        .fetch_one(pool)
        .await
}

pub(crate) async fn agent_can_reach(
    pool: &SqlitePool,
    integration_id: &str,
    agent_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 {REACH} AND a.id = ?2)"))
        .bind(integration_id)
        .bind(agent_id)
        .fetch_one(pool)
        .await
}

pub(crate) async fn inline_agent_can_authorize<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
    integration_id: &str,
    agent_id: &str,
    server: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 {REACH} AND a.id = ?2 AND EXISTS (
            SELECT 1 FROM integrations i WHERE i.id = ai.integration_id
                AND i.kind = 'mcp' AND json_extract(i.config, '$.server_kind') = 'http'
                AND json_extract(i.config, '$.auth') IS NOT 'bearer'
                AND json_extract(i.config, '$.status') = ?3
                AND json_extract(i.config, '$.server_target') = ?4
        ))"
    ))
    .bind(integration_id)
    .bind(agent_id)
    .bind(status::NEEDS_AUTHORIZATION)
    .bind(server)
    .fetch_one(executor)
    .await
}

/// Record with the tool result or completed inline authorization.
pub async fn record(
    conn: &mut SqliteConnection,
    agent_id: &str,
    integration_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        "INSERT INTO mcp_authorization_waiters (integration_id, agent_id)
         SELECT ai.integration_id, a.id {REACH} AND a.id = ?2
         ON CONFLICT(integration_id, agent_id) DO NOTHING"
    ))
    .bind(integration_id)
    .bind(agent_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Caller holds a live remote handle; check persisted state in the drain transaction.
pub(super) async fn drain(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Vec<Message>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let connected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM integrations WHERE id = ? AND kind = 'mcp'
           AND json_extract(config, '$.server_kind') = 'http'
           AND json_extract(config, '$.status') = ?)",
    )
    .bind(integration_id)
    .bind(status::CONNECTED)
    .fetch_one(&mut *tx)
    .await?;
    if !connected {
        return Ok(Vec::new());
    }

    let recipients: Vec<(String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT DISTINCT a.id, a.workstream {REACH} {HAS_WAITER}"
    ))
    .bind(integration_id)
    .fetch_all(&mut *tx)
    .await?;
    let payload = format!(
        "Remote MCP integration {} is connected. No earlier tool call was retried.",
        serde_json::Value::String(integration_id.to_string()),
    );
    let mut messages = Vec::with_capacity(recipients.len());
    for (agent_id, workstream) in recipients {
        messages.push(
            db::create_message(
                &mut *tx,
                &MessageSender::System,
                &agent_id,
                MessageType::System,
                Urgency::Normal,
                workstream.as_deref(),
                &payload,
                None,
                None,
            )
            .await?,
        );
    }
    sqlx::query("DELETE FROM mcp_authorization_waiters WHERE integration_id = ?")
        .bind(integration_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(messages)
}
