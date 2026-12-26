use crate::db::models::*;
use rmcp::model::Tool as McpTool;
use serde_json::{json, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS_A};
use super::{new_id, now};

// CRUD, visibility, and attach-pair ops. Fire/poll/status state lives in
// the sibling `integration_runtime` module.

pub(super) const INTEGRATION_COLUMNS: &str = "id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, created_at, updated_at";

const INTEGRATION_COLUMNS_I: &str = "i.id, i.kind, i.node_type, i.title, i.config, i.discoverable, i.scope, i.created_by_kind, i.created_by_id, i.credential_id, i.next_fire_at, i.last_fire_at, i.created_at, i.updated_at";

fn parse_config(integration_id: &str, config: &str) -> serde_json::Value {
    serde_json::from_str(config).unwrap_or_else(|error| {
        tracing::warn!(
            integration_id,
            %error,
            "Integration config JSON failed to parse; falling back to empty object"
        );
        serde_json::Value::default()
    })
}

impl<'r> sqlx::FromRow<'r, SqliteRow> for Integration {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        let r = IntegrationRow::from_row(row)?;
        Ok(Self {
            config: parse_config(&r.id, &r.config),
            id: r.id,
            kind: r.kind,
            node_type: r.node_type,
            title: r.title,
            discoverable: r.discoverable != 0,
            scope: r.scope,
            created_by_kind: r.created_by_kind,
            created_by_id: r.created_by_id,
            credential_id: r.credential_id,
            next_fire_at: r.next_fire_at,
            last_fire_at: r.last_fire_at,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
    }
}

struct NewIntegration<'a> {
    kind: &'a str,
    node_type: &'a str,
    title: &'a str,
    config: &'a str,
    discoverable: bool,
    scope: &'a str,
    created_by_kind: &'a str,
    created_by_id: &'a str,
    next_fire_at: Option<i64>,
    webhook_token: Option<&'a str>,
}

async fn insert_integration<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    new: NewIntegration<'_>,
) -> Result<Integration, sqlx::Error> {
    let id = new_id();
    let ts = now();
    sqlx::query(
        "INSERT INTO integrations (id, kind, node_type, title, config, discoverable, scope, created_by_kind, created_by_id, credential_id, next_fire_at, last_fire_at, webhook_token, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, NULL, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.kind)
    .bind(new.node_type)
    .bind(new.title)
    .bind(new.config)
    .bind(new.discoverable as i64)
    .bind(new.scope)
    .bind(new.created_by_kind)
    .bind(new.created_by_id)
    .bind(new.next_fire_at)
    .bind(new.webhook_token)
    .bind(ts)
    .bind(ts)
    .execute(executor)
    .await?;
    Ok(Integration {
        config: parse_config(&id, new.config),
        id,
        kind: new.kind.to_string(),
        node_type: new.node_type.to_string(),
        title: new.title.to_string(),
        discoverable: new.discoverable,
        scope: new.scope.to_string(),
        created_by_kind: new.created_by_kind.to_string(),
        created_by_id: new.created_by_id.to_string(),
        credential_id: None,
        next_fire_at: new.next_fire_at,
        last_fire_at: None,
        created_at: ts,
        updated_at: ts,
    })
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
    let new = NewIntegration {
        kind,
        node_type,
        title,
        config,
        discoverable,
        scope,
        created_by_kind,
        created_by_id,
        next_fire_at: None,
        webhook_token: None,
    };
    insert_integration(pool, new).await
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
    let mut tx = pool.begin().await?;
    let row = insert_integration(
        &mut *tx,
        NewIntegration {
            kind: new.kind,
            node_type: new.kind,
            title: new.title,
            config: new.config,
            discoverable: true,
            scope: "self_only",
            created_by_kind: new.created_by_kind,
            created_by_id: new.created_by_id,
            next_fire_at: new.next_fire_at,
            webhook_token: new.webhook_token,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(new.agent_id)
    .bind(&row.id)
    .bind(row.created_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

pub async fn get_integration(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Integration>, sqlx::Error> {
    let sql = format!("SELECT {INTEGRATION_COLUMNS} FROM integrations WHERE id = ?");
    sqlx::query_as(&sql).bind(id).fetch_optional(pool).await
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
    sqlx::query_as(&sql).fetch_all(pool).await
}

pub async fn update_integration(
    pool: &SqlitePool,
    id: &str,
    title: Option<&str>,
    config: Option<&str>,
    discoverable: Option<bool>,
) -> Result<Option<Integration>, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE integrations SET updated_at = ?, title = COALESCE(?, title), \
         config = COALESCE(?, config), discoverable = COALESCE(?, discoverable) WHERE id = ?",
    )
    .bind(now())
    .bind(title)
    .bind(config)
    .bind(discoverable.map(i64::from))
    .bind(id)
    .execute(pool)
    .await?;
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
    let sql = format!(
        "SELECT {INTEGRATION_COLUMNS} FROM integrations \
         WHERE discoverable = 1 \
           AND (scope = 'shared' OR (created_by_kind = 'agent' AND created_by_id = ?)) \
           AND (? IS NULL OR title LIKE '%' || ? || '%') \
           AND (? IS NULL OR node_type = ?) \
         ORDER BY created_at LIMIT ?"
    );
    sqlx::query_as(&sql)
        .bind(caller_agent_id)
        .bind(query)
        .bind(query)
        .bind(node_type)
        .bind(node_type)
        .bind(limit)
        .fetch_all(pool)
        .await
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
    sqlx::query_as(&sql)
        .bind(kind)
        .bind(agent_id)
        .bind(agent_id)
        .fetch_all(pool)
        .await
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
    Ok(delete_integrations_atomic(pool, &[id.to_string()]).await? > 0)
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

/// What is attached to `agent_id`, oldest attachment first.
pub async fn get_integrations_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    attached_to("?1", pool, agent_id).await
}

/// What a turn of `agent_id` may call: a fork uses its parent's integrations.
pub async fn get_integrations_for_turn(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    let owner = "COALESCE((SELECT ephemeral_parent_id FROM agents WHERE id = ?1), ?1)";
    attached_to(owner, pool, agent_id).await
}

async fn attached_to(
    owner: &str,
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<Integration>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {INTEGRATION_COLUMNS_I} \
         FROM integrations i \
         JOIN agent_integrations ai ON ai.integration_id = i.id \
         WHERE ai.agent_id = {owner} ORDER BY ai.rowid"
    ))
    .bind(agent_id)
    .fetch_all(pool)
    .await
}

/// Remembers the tools an MCP server lists, for when it is not connected.
/// Stored as text: nested, their schemas would be searched for secrets.
pub async fn set_mcp_tools(
    pool: &SqlitePool,
    integration_id: &str,
    tools: &Value,
) -> Result<(), sqlx::Error> {
    let tools = || tools.as_array().into_iter().flatten();
    let names: Vec<_> = tools().map(|tool| &tool["name"]).collect();
    let definition = |tool: &Value| {
        json!({"name": tool["name"], "description": tool["description"],
            "inputSchema": tool["inputSchema"]})
    };
    let tools: Vec<_> = tools().map(definition).collect();
    sqlx::query(
        "UPDATE integrations SET config =
         json_set(config, '$.tool_definitions', ?, '$.available_tools', json(?)) WHERE id = ?",
    )
    .bind(json!(tools).to_string())
    .bind(json!(names).to_string())
    .bind(integration_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The tools the MCP server of `row` offered when it last connected.
pub fn mcp_tools(row: &Integration) -> Vec<McpTool> {
    let stored = row.config["tool_definitions"].as_str().unwrap_or("[]");
    serde_json::from_str(stored).unwrap_or_else(|error| {
        tracing::warn!(integration_id = %row.id, %error, "Stored MCP tools are unreadable");
        Vec::new()
    })
}

/// Creator display_name is None for agent creators or deleted users.
#[derive(sqlx::FromRow)]
struct IntegrationWithCreatorRow {
    #[sqlx(flatten)]
    integration: Integration,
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
        .map(|r| (r.integration, r.creator_display_name))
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
    use std::collections::HashSet;

    #[tokio::test]
    async fn search_filters_and_hides_other_agents_private_rows() {
        let pool = crate::test_support::pool().await;
        let me = crate::test_support::agent(&pool, "me").await.id;
        let other = crate::test_support::agent(&pool, "other").await.id;
        for (kind, title, discoverable, scope, creator) in [
            ("http", "deploy api", true, "shared", &other),
            ("mcp", "deploy tools", true, "shared", &other),
            ("mcp", "notes", true, "shared", &other),
            ("http", "deploy mine", true, "self_only", &me),
            ("http", "deploy theirs", true, "self_only", &other),
            ("mcp", "deploy pending", true, "pending_review", &other),
            ("mcp", "deploy unlisted", false, "shared", &other),
        ] {
            create_integration(
                &pool,
                kind,
                kind,
                title,
                "{}",
                discoverable,
                scope,
                "agent",
                creator,
            )
            .await
            .unwrap();
        }
        // A user sharing the caller's id is not the caller.
        create_integration(
            &pool,
            "http",
            "http",
            "deploy user",
            "{}",
            true,
            "self_only",
            "user",
            &me,
        )
        .await
        .unwrap();

        let all = ["deploy api", "deploy tools", "notes", "deploy mine"];
        for (query, node_type, limit, expected) in [
            (None, None, 10, &all[..]),
            (Some("DEPLOY"), None, 10, &[all[0], all[1], all[3]]),
            (None, Some("mcp"), 10, &all[1..3]),
            (Some("deploy"), Some("mcp"), 10, &all[1..2]),
            (Some("mcp"), None, 10, &[]),
            (None, None, 1, &all[..1]),
        ] {
            let found = search_integrations(&pool, &me, query, node_type, limit)
                .await
                .unwrap();
            let titles: Vec<&str> = found.iter().map(|i| i.title.as_str()).collect();
            assert_eq!(titles, expected, "{query:?} {node_type:?} {limit}");
        }
    }

    #[tokio::test]
    async fn creator_name_is_joined_for_users_only() {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "worker").await.id;
        let alice = crate::db::create_user(&pool, "alice").await.unwrap().id;
        for (kind, id) in [("user", &alice), ("user", &agent), ("agent", &alice)] {
            let row = create_integration(
                &pool,
                "http",
                "http",
                "t",
                "{\"a\":1}",
                true,
                "shared",
                kind,
                id,
            )
            .await
            .unwrap();
            create_agent_integration(&pool, &agent, &row.id)
                .await
                .unwrap();
        }
        let rows = get_integrations_with_creators_for_agent(&pool, &agent)
            .await
            .unwrap();
        let creators: Vec<_> = rows.iter().map(|(_, name)| name.as_deref()).collect();
        assert_eq!(creators, [Some("alice"), None, None]);
        assert_eq!(rows[0].0.created_by_id, alice);
        assert_eq!(rows[0].0.config, serde_json::json!({"a": 1}));
    }

    /// Batched lookup must match per-id `get_agents_for_integration` results.
    #[tokio::test]
    async fn batched_lookup_matches_per_integration_lookup() {
        let pool = crate::test_support::pool().await;
        let a1 = crate::test_support::agent(&pool, "agent-one").await;
        let a2 = crate::test_support::agent(&pool, "agent-two").await;
        let mut ids = Vec::new();
        for title in ["int-a", "int-b", "int-c"] {
            let row = create_integration(
                &pool, "http", "http", title, "{}", true, "shared", "agent", &a1.id,
            )
            .await
            .expect("create integration");
            ids.push(row.id);
        }
        for (agent, int_id) in [(&a1, &ids[0]), (&a1, &ids[1]), (&a2, &ids[1])] {
            create_agent_integration(&pool, &agent.id, int_id)
                .await
                .expect("attach");
        }

        let batched = list_agents_for_integrations(&pool, &ids)
            .await
            .expect("batched lookup");
        for int_id in &ids {
            let per_id: HashSet<String> = get_agents_for_integration(&pool, int_id)
                .await
                .expect("per-id lookup")
                .into_iter()
                .map(|a| a.id)
                .collect();
            let from_batch: HashSet<String> =
                batched.get(int_id).into_iter().flatten().cloned().collect();
            assert_eq!(from_batch, per_id, "agent set mismatch for {int_id}");
        }
        assert!(
            !batched.contains_key(&ids[2]),
            "unattached integration must be absent from the map"
        );
        assert_eq!(batched.get(&ids[1]).map(Vec::len), Some(2));

        let empty = list_agents_for_integrations(&pool, &[])
            .await
            .expect("empty input");
        assert!(empty.is_empty());
    }
}
