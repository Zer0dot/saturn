use crate::db::models::*;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

/// `IS NOT` matches idx_agents_live's predicate; `!=` would scan every agent.
pub(crate) const GRAPH_NODES_SQL: &str = "SELECT id, title, role, status, workstream, parent_id,
            ephemeral_parent_id, avatar_path, model, error_message
     FROM agents WHERE status IS NOT 'terminated'";

/// Graph node for visualization (subset of Agent fields).
#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphNode {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub status: AgentStatus,
    pub workstream: Option<String>,
    pub parent_id: Option<String>,
    /// Ephemeral fork: the persistent agent whose history was inherited.
    pub ephemeral_parent_id: Option<String>,
    /// Cropped avatar upload path; serve via GET /files/{basename}.
    pub avatar_path: Option<String>,
    /// Per-agent model override; `None` means the agent runs the default tier.
    pub model: Option<String>,
    /// Set while `status` is errored.
    pub error_message: Option<String>,
}

/// Graph edge for visualization (message flow between agents/users/system).
/// Nonzero `unprocessed_count`/`pending_callback_count` keeps an edge "live"
/// past the client-side fade TTL regardless of `last_message_at`.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub message_count: i64,
    pub last_message_at: i64,
    /// Messages on this edge still unprocessed in the recipient's inbox.
    pub unprocessed_count: i64,
    /// Pending agent-to-agent callbacks `from` → `to`; 0 for user/system edges.
    pub pending_callback_count: i64,
    /// `"message"` (solid flow edge) or `"asked"` (dotted, asker→fork target).
    /// Consumers default a missing `kind` to `"message"` (old-snapshot compat).
    pub kind: String,
}

impl sqlx::FromRow<'_, SqliteRow> for GraphNode {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let id: String = row.try_get("id")?;
        let status: String = row.try_get("status")?;
        let status = status.parse().unwrap_or_else(|_| {
            tracing::warn!(%id, %status, "Invalid agent status, defaulting to Idle");
            AgentStatus::Idle
        });
        Ok(Self {
            title: row.try_get("title")?,
            role: row.try_get("role")?,
            status,
            workstream: row.try_get("workstream")?,
            parent_id: row.try_get("parent_id")?,
            ephemeral_parent_id: row.try_get("ephemeral_parent_id")?,
            avatar_path: row.try_get("avatar_path")?,
            model: row.try_get("model")?,
            error_message: row.try_get("error_message")?,
            id,
        })
    }
}

/// Production navigation uses /work for waits and needs no message-flow scan.
pub async fn get_graph_nodes(pool: &SqlitePool) -> Result<Vec<GraphNode>, sqlx::Error> {
    sqlx::query_as(GRAPH_NODES_SQL).fetch_all(pool).await
}

/// Get graph data: non-terminated agent nodes and message flow edges.
pub async fn get_graph_data(
    pool: &SqlitePool,
) -> Result<(Vec<GraphNode>, Vec<GraphEdge>), sqlx::Error> {
    let nodes = get_graph_nodes(pool).await?;
    let mut edges: Vec<GraphEdge> = sqlx::query_as(
        r#"SELECT CASE m.sender_kind
                  WHEN 'agent' THEN COALESCE(m.sender_id, 'unknown')
                  WHEN 'user' THEN 'user:' || COALESCE(m.sender_id, 'unknown')
                  WHEN 'system' THEN 'system'
                  ELSE 'unknown'
                END AS "from",
                m.to_agent AS "to",
                COUNT(*) AS message_count,
                MAX(m.created_at) AS last_message_at,
                SUM(CASE WHEN m.processed = 0 THEN 1 ELSE 0 END) AS unprocessed_count,
                CASE WHEN m.sender_kind = 'agent' THEN (
                    SELECT COUNT(*) FROM callbacks c
                    WHERE c.status = 'pending' AND c.sender_kind = 'agent'
                      AND c.sender_id = m.sender_id AND c.to_agent = m.to_agent
                ) ELSE 0 END AS pending_callback_count,
                'message' AS kind
         FROM messages m
         GROUP BY m.sender_kind, m.sender_id, m.to_agent"#,
    )
    .fetch_all(pool)
    .await?;

    // "Asked" edges: asker → fork's ephemeral_parent_id (not the fork), one
    // row per (asker, target) with pending_callback_count = N parallel asks.
    let asked: Vec<GraphEdge> = sqlx::query_as(
        r#"SELECT CASE c.sender_kind
                  WHEN 'agent' THEN c.sender_id
                  WHEN 'user' THEN 'user:' || c.sender_id
                  WHEN 'system' THEN 'system'
                  ELSE 'unknown'
                END AS "from",
                a.ephemeral_parent_id AS "to",
                0 AS message_count,
                MAX(c.created_at) AS last_message_at,
                0 AS unprocessed_count,
                COUNT(*) AS pending_callback_count,
                'asked' AS kind
         FROM callbacks c
         JOIN agents a ON a.id = c.to_agent
         WHERE c.status = 'pending' AND a.ephemeral_parent_id IS NOT NULL
         GROUP BY "from", a.ephemeral_parent_id"#,
    )
    .fetch_all(pool)
    .await?;
    edges.extend(asked);
    Ok((nodes, edges))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn graph_snapshot_keeps_node_fields_and_edge_shapes_in_order() {
        let pool = crate::db::memory_pool().await;
        crate::db::run_migrations(&pool).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO users (id, display_name, created_at) VALUES ('alice', 'Alice', 0);
             INSERT INTO agents (id, title, status, last_activity, created_at)
             VALUES ('a', 'A', 'idle', 0, 1), ('b', 'B', 'executing', 0, 2),
                    ('t', 'T', 'terminated', 0, 3);
             INSERT INTO agents (id, title, role, workstream, status, last_activity, parent_id,
                 ephemeral_parent_id, avatar_path, model, created_at)
             VALUES ('f', 'B', 'r', 'w', 'idle', 0, 'b', 'b', 'p.png', 'm', 4);
             INSERT INTO agents (id, title, status, last_activity, created_at)
             VALUES ('z', 'Z', 'bogus', 0, 0);
             INSERT INTO messages
                 (id, to_agent, msg_type, payload, created_at, sender_kind, sender_id, processed)
             VALUES ('m1', 'b', 'standard', '', 10, 'agent', 'a', 1),
                    ('m2', 'b', 'standard', '', 11, 'agent', 'a', 0),
                    ('m3', 'a', 'standard', '', 12, 'agent', 'b', 0),
                    ('m4', 'a', 'system', '', 13, 'system', NULL, 0),
                    ('m5', 'a', 'standard', '', 14, 'user', 'alice', 1),
                    ('m6', 'b', 'standard', '', 15, 'agent', NULL, 0),
                    ('m7', 'b', 'standard', '', 16, 'user', NULL, 0),
                    ('m8', 'b', 'standard', '', 17, 'webhook', 'x', 0);
             INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, status, created_at)
             VALUES ('c1', 'agent', 'a', 'b', 'pending', 18),
                    ('c2', 'agent', 'a', 'b', 'fulfilled', 19),
                    ('c3', 'agent', 'a', 'f', 'pending', 20),
                    ('c4', 'user', 'alice', 'f', 'pending', 21);",
        )
        .execute(&pool)
        .await
        .unwrap();

        let (nodes, edges) = get_graph_data(&pool).await.unwrap();
        let nodes: Vec<_> = nodes.iter().map(|n| (n.id.as_str(), &n.status)).collect();
        assert_eq!(
            nodes,
            [
                ("a", &AgentStatus::Idle),
                ("b", &AgentStatus::Executing),
                ("f", &AgentStatus::Idle),
                ("z", &AgentStatus::Idle),
            ]
        );
        let fork = serde_json::to_value(&get_graph_nodes(&pool).await.unwrap()[2]).unwrap();
        assert_eq!(
            fork,
            serde_json::json!({
                "id": "f", "title": "B", "role": "r", "status": "idle", "workstream": "w",
                "parent_id": "b", "ephemeral_parent_id": "b", "avatar_path": "p.png", "model": "m",
                "error_message": null
            })
        );
        let edges: Vec<_> = edges
            .iter()
            .map(|e| {
                let counts = (
                    e.message_count,
                    e.last_message_at,
                    e.unprocessed_count,
                    e.pending_callback_count,
                );
                (e.from.as_str(), e.to.as_str(), counts, e.kind.as_str())
            })
            .collect();
        assert_eq!(
            edges,
            [
                ("unknown", "b", (1, 15, 1, 0), "message"),
                ("a", "b", (2, 11, 1, 1), "message"),
                ("b", "a", (1, 12, 1, 0), "message"),
                ("system", "a", (1, 13, 1, 0), "message"),
                ("user:unknown", "b", (1, 16, 1, 0), "message"),
                ("user:alice", "a", (1, 14, 0, 0), "message"),
                ("unknown", "b", (1, 17, 1, 0), "message"),
                ("a", "b", (0, 20, 0, 1), "asked"),
                ("user:alice", "b", (0, 21, 0, 1), "asked"),
            ]
        );
    }
}
