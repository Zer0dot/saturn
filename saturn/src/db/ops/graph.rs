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
    /// Set on ephemeral forks — points to the persistent agent whose history
    /// was inherited at fork time. The visualizer renders forks as orbital
    /// satellites of this id rather than as ordinary canvas citizens.
    pub ephemeral_parent_id: Option<String>,
}

/// Graph edge for visualization (message flow between agents/users/system).
///
/// `unprocessed_count` and `pending_callback_count` let the visualizer render
/// an edge as "live" regardless of `last_message_at`: as long as there's work
/// in-flight (unread inbox, open callback obligation) the edge stays visible
/// past the client-side 15-min fade TTL.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub message_count: i64,
    pub last_message_at: i64,
    /// Messages on this edge still in the recipient's inbox (`processed = 0`).
    pub unprocessed_count: i64,
    /// Agent-to-agent callbacks from `from` → `to` with `status = 'pending'`.
    /// Always 0 for user / system edges — users don't owe callbacks to agents.
    pub pending_callback_count: i64,
    /// Edge kind: `"message"` for the existing message-flow edges, `"asked"` for
    /// transient ephemeral-ask edges (asker → target whose fork is answering).
    /// The visualizer renders "asked" with a dotted style; "message" stays
    /// solid. Defaults to `"message"` on deserialize so old clients/snapshots
    /// stay compatible.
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

/// Get graph data: non-terminated agent nodes and message flow edges.
pub async fn get_graph_data(
    pool: &SqlitePool,
) -> Result<(Vec<GraphNode>, Vec<GraphEdge>), sqlx::Error> {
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
        }
    })
    .collect();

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

    // Agent-to-agent pending callbacks only. User-facing (ask_user) callbacks
    // where `to_agent IS NULL` aren't edges in the agent graph — the visualizer
    // tracks those separately. User-asker and system-asker callbacks are
    // excluded via `sender_kind = 'agent'`; `pending_map` is keyed by agent id
    // and only consumed for the `sender_kind == "agent"` lookup below.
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

    // Ephemeral "asked" edges: in-flight callbacks where the responder is a
    // fork. The edge points asker → fork's `ephemeral_parent_id` (the target
    // whose history was inherited), NOT asker → fork — readers trace cascade
    // chains by following these dotted edges across the canvas. Aggregated
    // per (asker, target) pair so N parallel asks to the same target render
    // as one edge with `pending_callback_count = N`. Handles both agent and
    // user askers — the SELECT computes a normalized asker key
    // (`<agent_id>` or `user:<user_id>`, matching the message-flow edge
    // convention above).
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
