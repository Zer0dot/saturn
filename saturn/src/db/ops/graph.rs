use crate::db::models::*;
use sqlx::SqlitePool;

use super::agents::{row_to_agent, AGENT_COLUMNS};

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
}

/// Graph edge for visualization (message flow between agents/users/system).
/// Nonzero `unprocessed_count`/`pending_callback_count` keeps an edge "live"
/// past the client-side fade TTL regardless of `last_message_at`.
#[derive(Debug, Clone, serde::Serialize)]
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

#[derive(sqlx::FromRow)]
struct GraphEdgeRow {
    sender_kind: String,
    sender_id: Option<String>,
    to_agent: String,
    message_count: i64,
    last_message_at: i64,
    unprocessed_count: i64,
}

#[derive(sqlx::FromRow)]
struct PendingCallbackCountRow {
    sender_id: String,
    to_agent: String,
    pending_callback_count: i64,
}

/// Production navigation uses /work for waits and needs no message-flow scan.
pub async fn get_graph_nodes(pool: &SqlitePool) -> Result<Vec<GraphNode>, sqlx::Error> {
    let nodes: Vec<GraphNode> = sqlx::query_as::<_, AgentRow>(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents WHERE status != 'terminated'"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        let agent = row_to_agent(r);
        GraphNode {
            id: agent.id,
            title: agent.title,
            role: agent.role,
            status: agent.status,
            workstream: agent.workstream,
            parent_id: agent.parent_id,
            ephemeral_parent_id: agent.ephemeral_parent_id,
            avatar_path: agent.avatar_path,
            model: agent.model,
        }
    })
    .collect();
    Ok(nodes)
}

/// Get graph data: non-terminated agent nodes and message flow edges.
pub async fn get_graph_data(
    pool: &SqlitePool,
) -> Result<(Vec<GraphNode>, Vec<GraphEdge>), sqlx::Error> {
    let nodes = get_graph_nodes(pool).await?;
    let edge_rows = sqlx::query_as::<_, GraphEdgeRow>(
        "SELECT sender_kind,
                sender_id,
                to_agent,
                COUNT(*)                                      AS message_count,
                MAX(created_at)                               AS last_message_at,
                SUM(CASE WHEN processed = 0 THEN 1 ELSE 0 END) AS unprocessed_count
         FROM messages
         GROUP BY sender_kind, sender_id, to_agent",
    )
    .fetch_all(pool)
    .await?;

    // Only agent→agent pending callbacks; user-facing/user-system asks excluded.
    let pending_callbacks = sqlx::query_as::<_, PendingCallbackCountRow>(
        "SELECT sender_id,
                to_agent AS to_agent,
                COUNT(*) AS pending_callback_count
         FROM callbacks
         WHERE status = 'pending'
           AND to_agent IS NOT NULL
           AND sender_kind = 'agent'
           AND sender_id IS NOT NULL
         GROUP BY sender_id, to_agent",
    )
    .fetch_all(pool)
    .await?;

    let pending_map: std::collections::HashMap<(String, String), i64> = pending_callbacks
        .into_iter()
        .map(|r| ((r.sender_id, r.to_agent), r.pending_callback_count))
        .collect();

    let mut edges: Vec<GraphEdge> = edge_rows
        .into_iter()
        .map(|r| {
            let from = match r.sender_kind.as_str() {
                "agent" => r.sender_id.clone().unwrap_or_else(|| "unknown".into()),
                "user" => format!("user:{}", r.sender_id.as_deref().unwrap_or("unknown")),
                "system" => "system".to_string(),
                _ => "unknown".to_string(),
            };
            let pending_callback_count = if r.sender_kind == "agent" {
                r.sender_id
                    .as_ref()
                    .and_then(|sid| pending_map.get(&(sid.clone(), r.to_agent.clone())).copied())
                    .unwrap_or(0)
            } else {
                0
            };
            GraphEdge {
                from,
                to: r.to_agent,
                message_count: r.message_count,
                last_message_at: r.last_message_at,
                unprocessed_count: r.unprocessed_count,
                pending_callback_count,
                kind: "message".to_string(),
            }
        })
        .collect();

    // "Asked" edges: asker → fork's ephemeral_parent_id (not the fork), one
    // row per (asker, target) with pending_callback_count = N parallel asks.
    let asked_rows: Vec<AskedEdgeRow> = sqlx::query_as(
        "SELECT CASE c.sender_kind
                  WHEN 'agent'  THEN c.sender_id
                  WHEN 'user'   THEN 'user:' || c.sender_id
                  WHEN 'system' THEN 'system'
                  ELSE 'unknown'
                END                                                AS asker,
                a.ephemeral_parent_id                              AS target,
                COUNT(*)                                           AS ask_count,
                MAX(c.created_at)                                  AS last_asked_at
         FROM callbacks c
         JOIN agents a ON a.id = c.to_agent
         WHERE c.status = 'pending'
           AND a.ephemeral_parent_id IS NOT NULL
         GROUP BY asker, a.ephemeral_parent_id",
    )
    .fetch_all(pool)
    .await?;

    for r in asked_rows {
        edges.push(GraphEdge {
            from: r.asker,
            to: r.target,
            message_count: 0,
            last_message_at: r.last_asked_at,
            unprocessed_count: 0,
            pending_callback_count: r.ask_count,
            kind: "asked".to_string(),
        });
    }

    Ok((nodes, edges))
}

#[derive(sqlx::FromRow)]
struct AskedEdgeRow {
    asker: String,
    target: String,
    ask_count: i64,
    last_asked_at: i64,
}
