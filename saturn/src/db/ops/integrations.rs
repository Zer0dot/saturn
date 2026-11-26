use crate::db::models::*;
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS_A};
use super::{new_id, now};

// CRUD, visibility, and attach-pair ops. Fire/poll/status state lives in
// the sibling `integration_runtime` module.

pub(super) const INTEGRATION_COLUMNS: &str = "id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, created_at, updated_at";

const INTEGRATION_COLUMNS_I: &str = "i.id, i.kind, i.node_type, i.title, i.config, i.discoverable, i.scope, i.created_by_kind, i.created_by_id, i.credential_id, i.next_fire_at, i.last_fire_at, i.created_at, i.updated_at";

pub(super) fn row_to_integration(r: IntegrationRow) -> Integration {
    let config = match serde_json::from_str(&r.config) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                integration_id = %r.id,
                error = %e,
                "Integration config JSON failed to parse; falling back to empty object"
            );
            serde_json::Value::default()
        }
    };
    Integration {
        id: r.id,
        kind: r.kind,
        node_type: r.node_type,
        title: r.title,
        config,
        discoverable: r.discoverable != 0,
        scope: r.scope,
        created_by_kind: r.created_by_kind,
        created_by_id: r.created_by_id,
        credential_id: r.credential_id,
        next_fire_at: r.next_fire_at,
        last_fire_at: r.last_fire_at,
        created_at: r.created_at,
        updated_at: r.updated_at,
    }
}

pub async fn create_integration(
    pool: &SqlitePool,
    kind: &str,
    node_type: &str,
    title: &str,
    config: &str,
    discoverable: bool,
    scope: &str,
    created_by_kind: &str,
    created_by_id: &str,
) -> Result<Integration, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO integrations (id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?)",
    )
    .bind(&id)
    .bind(kind)
    .bind(node_type)
    .bind(title)
    .bind(config)
    .bind(discoverable as i64)
    .bind(scope)
    .bind(created_by_kind)
    .bind(created_by_id)
    .bind(ts)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(Integration {
        config: parse_new_config(&id, config),
        id,
        kind: kind.to_string(),
        node_type: node_type.to_string(),
        title: title.to_string(),
        discoverable,
        scope: scope.to_string(),
        created_by_kind: created_by_kind.to_string(),
        created_by_id: created_by_id.to_string(),
        credential_id: None,
        next_fire_at: None,
        last_fire_at: None,
        created_at: ts,
        updated_at: ts,
    })
}

fn parse_new_config(id: &str, config: &str) -> serde_json::Value {
    serde_json::from_str(config).unwrap_or_else(|e| {
        tracing::warn!(
            integration_id = %id,
            error = %e,
            "Integration created with unparseable config JSON; returning empty object"
        );
        serde_json::Value::default()
    })
}

/// A discoverable `self_only` integration plus its first agent attachment.
pub struct NewAttachedIntegration<'a> {
    /// Also stored as `node_type`.
    pub kind: &'a str,
    pub title: &'a str,
    pub config: &'a str,
    pub created_by_kind: &'a str,
    pub created_by_id: &'a str,
    pub agent_id: &'a str,
    pub next_fire_at: Option<i64>,
    pub webhook_token: Option<&'a str>,
}

impl<'a> NewAttachedIntegration<'a> {
    /// Created by `agent_id` and attached to it.
    pub fn by_agent(kind: &'a str, title: &'a str, config: &'a str, agent_id: &'a str) -> Self {
        Self {
            kind,
            title,
            config,
            created_by_kind: "agent",
            created_by_id: agent_id,
            agent_id,
            next_fire_at: None,
            webhook_token: None,
        }
    }
}

/// Inserts the row and its attachment in one transaction, so no integration
/// is ever left unattached by a failed second write.
pub async fn create_attached_integration(
    pool: &SqlitePool,
    new: &NewAttachedIntegration<'_>,
) -> Result<Integration, sqlx::Error> {
    let id = new_id();
    let ts = now();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO integrations (id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, webhook_token, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, 1, 'self_only', ?, ?, NULL, ?, NULL, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.kind)
    .bind(new.kind)
    .bind(new.title)
    .bind(new.config)
    .bind(new.created_by_kind)
    .bind(new.created_by_id)
    .bind(new.next_fire_at)
    .bind(new.webhook_token)
    .bind(ts)
    .bind(ts)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(new.agent_id)
    .bind(&id)
    .bind(ts)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Integration {
        config: parse_new_config(&id, new.config),
        id,
        kind: new.kind.to_string(),
        node_type: new.kind.to_string(),
        title: new.title.to_string(),
        discoverable: true,
        scope: "self_only".to_string(),
        created_by_kind: new.created_by_kind.to_string(),
        created_by_id: new.created_by_id.to_string(),
        credential_id: None,
        next_fire_at: new.next_fire_at,
        last_fire_at: None,
        created_at: ts,
        updated_at: ts,
    })
}

pub async fn get_integration(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Integration>, sqlx::Error> {
    let sql = format!("SELECT {INTEGRATION_COLUMNS} FROM integrations WHERE id = ?");
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|opt| opt.map(row_to_integration))
}

/// Whether `agent_id` created `int_id` or has it attached — the same reach
/// test `list_integrations_of_kind_visible_to_agent` applies, for one row.
pub async fn agent_can_reach_integration(
    pool: &SqlitePool,
    agent_id: &str,
    int_id: &str,
) -> Result<bool, sqlx::Error> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM integrations \
         WHERE id = ? \
           AND ( \
             (created_by_kind = 'agent' AND created_by_id = ?) \
             OR id IN (SELECT integration_id FROM agent_integrations WHERE agent_id = ?) \
           )",
    )
    .bind(int_id)
    .bind(agent_id)
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

pub async fn list_integrations(pool: &SqlitePool) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!("SELECT {INTEGRATION_COLUMNS} FROM integrations ORDER BY created_at");
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

pub async fn update_integration(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    config: Option<&str>,
    discoverable: Option<bool>,
) -> Result<Option<Integration>, sqlx::Error> {
    let ts = now();
    let mut sets = vec!["updated_at = ?"];
    if title.is_some() {
        sets.push("title = ?");
    }
    if config.is_some() {
        sets.push("config = ?");
    }
    if discoverable.is_some() {
        sets.push("discoverable = ?");
    }

    let sql = format!("UPDATE integrations SET {} WHERE id = ?", sets.join(", "));
    let mut query = sqlx::query(&sql).bind(ts);
    if let Some(t) = title {
        query = query.bind(t);
    }
    if let Some(c) = config {
        query = query.bind(c);
    }
    if let Some(d) = discoverable {
        query = query.bind(d as i64);
    }
    query = query.bind(id);

    let result = query.execute(pool).await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    get_integration(pool, id).await
}

pub(crate) struct WatcherMetadataUpdate {
    pub reseeded_next_fire_at: Option<i64>,
    pub errors_reset: bool,
}

pub(crate) async fn patch_watcher_metadata(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<WatcherMetadataUpdate>, sqlx::Error> {
    // Reserve the write before reading cursor, credentials, and re-enable state.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let raw: Option<String> =
        sqlx::query_scalar("SELECT config FROM integrations WHERE id = ? AND kind = 'watcher'")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut config: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&raw).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let was_enabled = config
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let reenable = patch.get("enabled").and_then(|v| v.as_bool()) == Some(true) && !was_enabled;
    let errors_reset = reenable
        && config
            .get("consecutive_errors")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0;
    config.extend(patch.clone());
    if config.get("priority").and_then(|v| v.as_bool()) == Some(true)
        && config.get("persistent").and_then(|v| v.as_bool()) != Some(true)
    {
        return Err(sqlx::Error::Protocol(
            "priority: true requires persistent: true".into(),
        ));
    }
    if reenable {
        config.insert("consecutive_errors".into(), serde_json::json!(0));
    }
    let ts = now();
    let reseeded_next_fire_at = if reenable
        && !super::credentials::watcher_has_unaccepted_credentials(&mut *tx, id).await?
    {
        Some(ts)
    } else {
        None
    };
    sqlx::query(
        "UPDATE integrations SET title = COALESCE(?, title), config = ?, \
         next_fire_at = COALESCE(?, next_fire_at), updated_at = ? WHERE id = ?",
    )
    .bind(title)
    .bind(serde_json::Value::Object(config).to_string())
    .bind(reseeded_next_fire_at)
    .bind(ts)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(WatcherMetadataUpdate {
        reseeded_next_fire_at,
        errors_reset,
    }))
}

/// Search discoverable integrations: only `scope = 'shared'` ones, or ones
/// the caller created. Other agents' self_only/pending_review rows are hidden.
pub async fn search_integrations(
    pool: &SqlitePool,
    caller_agent_id: &str,
    query: Option<&str>,
    node_type: Option<&str>,
    limit: i64,
) -> Result<Vec<Integration>, sqlx::Error> {
    let mut sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE discoverable = 1 \
           AND (scope = 'shared' OR (created_by_kind = 'agent' AND created_by_id = ?))"
    );
    if query.is_some() {
        sql.push_str(" AND title LIKE '%' || ? || '%'");
    }
    if node_type.is_some() {
        sql.push_str(" AND node_type = ?");
    }
    sql.push_str(" ORDER BY created_at LIMIT ?");

    let mut q = sqlx::query_as::<_, IntegrationRow>(&sql).bind(caller_agent_id);
    if let Some(qry) = query {
        q = q.bind(qry);
    }
    if let Some(nt) = node_type {
        q = q.bind(nt);
    }
    q = q.bind(limit);

    q.fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Integrations of `kind` visible to the caller: created by the caller, or
/// currently attached via `agent_integrations`. OR-with-IN (not UNION
/// DISTINCT) avoids listing a row twice when the caller is both.
pub async fn list_integrations_of_kind_visible_to_agent(
    pool: &SqlitePool,
    kind: &str,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE kind = ? \
           AND ( \
             (created_by_kind = 'agent' AND created_by_id = ?) \
             OR id IN (SELECT integration_id FROM agent_integrations WHERE agent_id = ?) \
           ) \
         ORDER BY created_at"
    );
    sqlx::query_as::<_, IntegrationRow>(&sql)
        .bind(kind)
        .bind(agent_id)
        .bind(agent_id)
        .fetch_all(pool)
        .await
        .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Detach the caller from an integration; deletes the row too if no agents
/// remain attached. Outcome lets callers pick the right SSE event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachOutcome {
    /// Detached; other agents still attached so the row stays.
    Detached,
    /// Detached and the row was removed (no attachments left).
    DetachedAndDeleted,
    /// Was not attached; nothing changed.
    NotAttached,
}

pub async fn detach_or_delete_integration(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<DetachOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let detach_result =
        sqlx::query("DELETE FROM agent_integrations WHERE agent_id = ? AND integration_id = ?")
            .bind(agent_id)
            .bind(integration_id)
            .execute(&mut *tx)
            .await?;
    if detach_result.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(DetachOutcome::NotAttached);
    }

    let remaining: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM agent_integrations WHERE integration_id = ?")
            .bind(integration_id)
            .fetch_one(&mut *tx)
            .await?;
    if remaining.0 > 0 {
        tx.commit().await?;
        return Ok(DetachOutcome::Detached);
    }

    sqlx::query("DELETE FROM integrations WHERE id = ?")
        .bind(integration_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(DetachOutcome::DetachedAndDeleted)
}

pub async fn delete_integration(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    // Atomic: a crash mid-way would otherwise orphan agent_integrations rows.
    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    let result = sqlx::query("DELETE FROM integrations WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Delete several integrations (+ links) in one transaction — a partial
/// teardown of a multi-half integration strands the shared credential and
/// trips the install pre-flight on the survivor. Returns rows deleted.
pub async fn delete_integrations_atomic(
    pool: &SqlitePool,
    ids: &[String],
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut deleted = 0u64;
    for id in ids {
        sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query("DELETE FROM integrations WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        deleted += result.rows_affected();
    }
    tx.commit().await?;
    Ok(deleted)
}

pub async fn create_agent_integration(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<AgentIntegration, sqlx::Error> {
    let id = new_id();
    let ts = now();

    sqlx::query(
        "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(agent_id)
    .bind(integration_id)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(AgentIntegration {
        id,
        agent_id: agent_id.to_string(),
        integration_id: integration_id.to_string(),
        created_at: ts,
    })
}

pub async fn delete_agent_integration_by_pair(
    pool: &SqlitePool,
    agent_id: &str,
    integration_id: &str,
) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("DELETE FROM agent_integrations WHERE agent_id = ? AND integration_id = ?")
            .bind(agent_id)
            .bind(integration_id)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_integrations_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    sqlx::query_as::<_, IntegrationRow>(&format!(
        "SELECT {INTEGRATION_COLUMNS_I} \
         FROM integrations i \
         JOIN agent_integrations ai ON ai.integration_id = i.id \
         WHERE ai.agent_id = ?"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_integration).collect())
}

/// Row for `get_integrations_with_creators_for_agent`: integration columns
/// plus creator display_name (None for agent creators or deleted users).
#[derive(sqlx::FromRow)]
struct IntegrationWithCreatorRow {
    id: String,
    kind: String,
    node_type: String,
    title: String,
    config: String,
    discoverable: i64,
    scope: String,
    created_by_kind: String,
    created_by_id: String,
    credential_id: Option<String>,
    next_fire_at: Option<i64>,
    last_fire_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    creator_display_name: Option<String>,
}

pub async fn get_integrations_with_creators_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<(Integration, Option<String>)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, IntegrationWithCreatorRow>(&format!(
        "SELECT {INTEGRATION_COLUMNS_I}, u.display_name AS creator_display_name \
         FROM integrations i \
         JOIN agent_integrations ai ON ai.integration_id = i.id \
         LEFT JOIN users u ON i.created_by_kind = 'user' AND u.id = i.created_by_id \
         WHERE ai.agent_id = ?"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let integration_row = IntegrationRow {
                id: r.id,
                kind: r.kind,
                node_type: r.node_type,
                title: r.title,
                config: r.config,
                discoverable: r.discoverable,
                scope: r.scope,
                created_by_kind: r.created_by_kind,
                created_by_id: r.created_by_id,
                credential_id: r.credential_id,
                next_fire_at: r.next_fire_at,
                last_fire_at: r.last_fire_at,
                created_at: r.created_at,
                updated_at: r.updated_at,
            };
            (row_to_integration(integration_row), r.creator_display_name)
        })
        .collect())
}

pub async fn get_agents_for_integration(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Vec<Agent>, sqlx::Error> {
    sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS_A}
         FROM agents a
         JOIN agent_integrations ai ON ai.agent_id = a.id
         WHERE ai.integration_id = ?"
    ))
    .bind(integration_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(row_to_agent).collect())
}

/// Batched `get_agents_for_integration`: attached agent ids grouped per
/// integration. Same `agents` JOIN + rowid order as the per-id query;
/// unattached integrations are absent from the map (missing key == empty).
pub async fn list_agents_for_integrations(
    pool: &SqlitePool,
    integration_ids: &[String],
) -> sqlx::Result<std::collections::HashMap<String, Vec<String>>> {
    let mut map = std::collections::HashMap::new();
    if integration_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = "?,".repeat(integration_ids.len());
    let placeholders = placeholders.trim_end_matches(',');
    let sql = format!(
        "SELECT ai.integration_id, a.id
         FROM agents a
         JOIN agent_integrations ai ON ai.agent_id = a.id
         WHERE ai.integration_id IN ({placeholders})
         ORDER BY ai.rowid"
    );
    let mut q = sqlx::query_as::<_, (String, String)>(&sql);
    for id in integration_ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(pool).await?;
    for (integration_id, agent_id) in rows {
        map.entry(integration_id)
            .or_insert_with(Vec::new)
            .push(agent_id);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn test_pool() -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("test pool");
        crate::db::run_migrations(&pool).await.expect("migrations");
        pool
    }

    /// Batched lookup must match per-id `get_agents_for_integration` results.
    #[tokio::test]
    async fn batched_lookup_matches_per_integration_lookup() {
        let pool = test_pool().await;
        let a1 = crate::db::create_agent(
            &pool,
            "agent-one",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .expect("agent one");
        let a2 = crate::db::create_agent(
            &pool,
            "agent-two",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .expect("agent two");

        let int_a = create_integration(
            &pool, "http", "http", "int-a", "{}", true, "shared", "agent", &a1.id,
        )
        .await
        .expect("int a");
        let int_b = create_integration(
            &pool, "http", "http", "int-b", "{}", true, "shared", "agent", &a1.id,
        )
        .await
        .expect("int b");
        let int_c = create_integration(
            &pool, "http", "http", "int-c", "{}", true, "shared", "agent", &a1.id,
        )
        .await
        .expect("int c");

        create_agent_integration(&pool, &a1.id, &int_a.id)
            .await
            .expect("attach a1-intA");
        create_agent_integration(&pool, &a1.id, &int_b.id)
            .await
            .expect("attach a1-intB");
        create_agent_integration(&pool, &a2.id, &int_b.id)
            .await
            .expect("attach a2-intB");

        let ids = vec![int_a.id.clone(), int_b.id.clone(), int_c.id.clone()];
        let batched = list_agents_for_integrations(&pool, &ids)
            .await
            .expect("batched lookup");

        for int_id in &ids {
            let per_id: std::collections::HashSet<String> =
                get_agents_for_integration(&pool, int_id)
                    .await
                    .expect("per-id lookup")
                    .into_iter()
                    .map(|a| a.id)
                    .collect();
            let from_batch: std::collections::HashSet<String> = batched
                .get(int_id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            assert_eq!(from_batch, per_id, "agent set mismatch for {int_id}");
        }
        assert!(
            !batched.contains_key(&int_c.id),
            "unattached integration must be absent from the map"
        );
        assert_eq!(batched.get(&int_b.id).map(Vec::len), Some(2));

        let empty = list_agents_for_integrations(&pool, &[])
            .await
            .expect("empty input");
        assert!(empty.is_empty());
    }
}
