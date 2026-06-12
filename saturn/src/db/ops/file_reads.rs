use crate::db::models::*;
use sqlx::SqlitePool;

use super::now;

// =============================================================================
// File Reads Operations (for optimistic concurrency)
// =============================================================================

/// Record or update a file read for an agent.
/// Uses INSERT OR REPLACE to update the hash if the agent reads the same file again.
pub async fn upsert_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
    file_hash: &str,
) -> Result<FileRead, sqlx::Error> {
    let ts = now();

    sqlx::query(
        "INSERT OR REPLACE INTO file_reads (agent_id, file_path, file_hash, read_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(file_path)
    .bind(file_hash)
    .bind(ts)
    .execute(pool)
    .await?;

    Ok(FileRead {
        agent_id: agent_id.to_string(),
        file_path: file_path.to_string(),
        file_hash: file_hash.to_string(),
        read_at: ts,
    })
}

/// Get the last read of a file by an agent.
/// Returns None if the agent has never read this file.
pub async fn get_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
) -> Result<Option<FileRead>, sqlx::Error> {
    sqlx::query_as::<_, FileReadRow>(
        "SELECT agent_id, file_path, file_hash, read_at
         FROM file_reads
         WHERE agent_id = ? AND file_path = ?",
    )
    .bind(agent_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await
    .map(|opt| {
        opt.map(|row| FileRead {
            agent_id: row.agent_id,
            file_path: row.file_path,
            file_hash: row.file_hash,
            read_at: row.read_at,
        })
    })
}

/// Delete all file reads for an agent (used when agent is terminated).
pub async fn delete_file_reads_for_agent(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM file_reads WHERE agent_id = ?")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}
