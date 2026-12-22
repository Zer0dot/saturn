use crate::db::models::*;
use sqlx::SqlitePool;

use super::now;

/// Record or update a file read for an agent (upserts the hash on re-read).
pub async fn upsert_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
    file_hash: &str,
) -> Result<FileRead, sqlx::Error> {
    let read_at = now();
    sqlx::query(
        "INSERT OR REPLACE INTO file_reads (agent_id, file_path, file_hash, read_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(file_path)
    .bind(file_hash)
    .bind(read_at)
    .execute(pool)
    .await?;
    Ok(FileRead {
        agent_id: agent_id.to_string(),
        file_path: file_path.to_string(),
        file_hash: file_hash.to_string(),
        read_at,
    })
}

/// Get the last read of a file by an agent, or `None` if never read.
pub async fn get_file_read(
    pool: &SqlitePool,
    agent_id: &str,
    file_path: &str,
) -> Result<Option<FileRead>, sqlx::Error> {
    sqlx::query_as(
        "SELECT agent_id, file_path, file_hash, read_at
         FROM file_reads
         WHERE agent_id = ? AND file_path = ?",
    )
    .bind(agent_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await
}
