//! Per-agent grants to reach a non-public host, approved by the human user.

use super::now;
use sqlx::SqlitePool;

/// One approved `(host, ip)` pair. Both are matched at request time — the ip
/// pins the grant so a re-resolved hostname can't redirect it elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGrant {
    pub host: String,
    pub ip: String,
}

/// Records `ips` as granted for `host` on this agent. Host is lowercased so
/// lookups match the URL parser's normalized form.
pub async fn add_agent_host_grant(
    pool: &SqlitePool,
    agent_id: &str,
    host: &str,
    ips: &[String],
) -> Result<(), sqlx::Error> {
    let host = host.to_ascii_lowercase();
    for ip in ips {
        sqlx::query(
            "INSERT OR REPLACE INTO agent_host_grant (agent_id, host, ip, granted_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(agent_id)
        .bind(&host)
        .bind(ip)
        .bind(now())
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn get_agent_host_grants(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<HostGrant>, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT host, ip FROM agent_host_grant WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(host, ip)| HostGrant { host, ip })
        .collect())
}

/// One row of the canvas-wide audit view: who can reach what, and since when.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HostGrantEntry {
    pub agent_id: String,
    pub agent_title: String,
    pub host: String,
    pub ip: String,
    pub granted_at: i64,
}

/// Every grant on the canvas, newest host first. Terminated agents are
/// excluded — their grants are already unreachable and would only clutter the
/// list a user is scanning to answer "who can reach my network".
pub async fn list_all_host_grants(pool: &SqlitePool) -> Result<Vec<HostGrantEntry>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT g.agent_id, a.title, g.host, g.ip, g.granted_at \
         FROM agent_host_grant g \
         JOIN agents a ON a.id = g.agent_id \
         WHERE a.status != 'terminated' \
         ORDER BY g.host, a.title, g.ip",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(agent_id, agent_title, host, ip, granted_at)| HostGrantEntry {
                agent_id,
                agent_title,
                host,
                ip,
                granted_at,
            },
        )
        .collect())
}

/// Revokes every address approved for `host` on this agent — they were minted
/// together by one approval, so they retire together. Returns rows removed.
/// `host` must already be canonicalized (`ssrf_guard::canonical_host`).
pub async fn delete_agent_host_grant(
    pool: &SqlitePool,
    agent_id: &str,
    host: &str,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM agent_host_grant WHERE agent_id = ? AND host = ?")
        .bind(agent_id)
        .bind(host.to_ascii_lowercase())
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}
