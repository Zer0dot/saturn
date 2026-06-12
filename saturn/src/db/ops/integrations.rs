use crate::db::models::*;
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS_A};
use super::{new_id, now};

// =============================================================================
// Integration Operations
//
// CRUD, visibility/search, and attach-pair operations. Fire/poll/status
// state writes and due queries live in the sibling `integration_runtime`
// module.
// =============================================================================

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

    let parsed_config = match serde_json::from_str(config) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                integration_id = %id,
                error = %e,
                "Integration created with unparseable config JSON; returning empty object"
            );
            serde_json::Value::default()
        }
    };

    Ok(Integration {
        id,
        kind: kind.to_string(),
        node_type: node_type.to_string(),
        title: title.to_string(),
        config: parsed_config,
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

/// Search discoverable integrations, scoped so callers only see:
/// - integrations explicitly marked `scope = 'shared'`, OR
/// - integrations the calling agent created themselves
///   (`created_by_kind = 'agent' AND created_by_id = caller_agent_id`).
///
/// Other agents' `self_only` / `pending_review` integrations are hidden.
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

/// List every integration of `kind` the caller cares about — ones the
/// caller created (`created_by_kind='agent' AND created_by_id=?`) OR ones
/// the caller is currently attached to via `agent_integrations`.
///
/// Used by `list_schedules` (kind="schedule") and `list_watchers`
/// (kind="watcher"). The OR-with-IN (rather than UNION DISTINCT) keeps a
/// row from showing twice when the caller is both creator and target.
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

/// Detach the caller from an integration in a single transaction. If no
/// other agents remain attached after the detach, the integration row is
/// also deleted (mirrors the detach REST endpoint's DELETE semantics).
///
/// Returns the outcome so callers can shape their response and pick the
/// right SSE event (`IntegrationDetached` vs `IntegrationDeleted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachOutcome {
    /// The agent was detached; the integration row stays because other
    /// agents are still attached.
    Detached,
    /// The agent was detached and the integration row was removed because
    /// it had no remaining attachments.
    DetachedAndDeleted,
    /// The agent was not attached in the first place. No row mutated.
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
    // Cascade-delete connections and the integration row atomically: a crash
    // between the two statements would otherwise orphan agent_integrations rows.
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

/// Delete several integration rows (and their `agent_integrations` links) in a
/// single transaction. Backs the atomic catalog uninstall so a multi-half
/// integration is torn down all at once — there's no window where one half is
/// gone and the other lingers (which strands the shared credential and trips
/// the install pre-flight on the survivor). Returns the rows deleted.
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

// =============================================================================
// Agent-Integration Connection Operations
// =============================================================================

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

/// Single-query variant of `get_integrations_for_agent` that also resolves the
/// creator's user `display_name` for any integration with `created_by_kind = 'user'`.
///
/// Each tuple is `(integration, creator_display_name)` where the second element
/// is `Some(display_name)` when the creator is a known user, and `None` otherwise
/// (agent-created integrations, or user rows that have since been deleted).
///
/// Replaces the N+1 pattern of "fetch integrations, then call get_user per row".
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

/// Batched form of `get_agents_for_integration`: one `IN (...)` query for many
/// integrations, returning attached agent ids grouped per integration id.
/// Keeps the same `agents` JOIN as the per-id query so dangling attachment
/// rows are filtered identically, and orders by attachment rowid within each
/// integration — the order the per-id index scan yields. Integrations with no
/// attachments are absent from the map — callers treat a missing key as an
/// empty list.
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

    /// Locks `list_agents_for_integrations` to the semantics of calling
    /// `get_agents_for_integration` once per id: same agent sets grouped per
    /// integration, unattached integrations absent from the map.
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
