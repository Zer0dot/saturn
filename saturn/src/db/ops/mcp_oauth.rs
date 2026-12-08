//! Encrypted OAuth records and pending authorization states for remote MCP
//! integrations. Callers encrypt; these functions only move blobs.

use sqlx::{Executor, Sqlite, SqlitePool};

use super::now;

/// The encrypted record and its version for compare-and-swap writes.
pub async fn get_mcp_oauth_record(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Option<(Vec<u8>, i64)>, sqlx::Error> {
    sqlx::query_as("SELECT encrypted_record, version FROM mcp_oauth WHERE integration_id = ?")
        .bind(integration_id)
        .fetch_optional(pool)
        .await
}

/// Writes the record only if it is still at `expected` (`None`: no record
/// yet). Returns false when another writer got there first.
pub async fn put_mcp_oauth_record<'e>(
    executor: impl Executor<'e, Database = Sqlite>,
    integration_id: &str,
    blob: &[u8],
    expected: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let done =
        match expected {
            None => sqlx::query(
                "INSERT INTO mcp_oauth (integration_id, encrypted_record, version, updated_at) \
             VALUES (?, ?, 1, ?) ON CONFLICT(integration_id) DO NOTHING",
            )
            .bind(integration_id)
            .bind(blob)
            .bind(now())
            .execute(executor)
            .await?,
            Some(version) => sqlx::query(
                "UPDATE mcp_oauth SET encrypted_record = ?, version = version + 1, updated_at = ? \
             WHERE integration_id = ? AND version = ?",
            )
            .bind(blob)
            .bind(now())
            .bind(integration_id)
            .bind(version)
            .execute(executor)
            .await?,
        };
    Ok(done.rows_affected() == 1)
}

/// Removes and returns the record, so revocation can still read it.
pub async fn take_mcp_oauth_record(
    pool: &SqlitePool,
    integration_id: &str,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar("DELETE FROM mcp_oauth WHERE integration_id = ? RETURNING encrypted_record")
        .bind(integration_id)
        .fetch_optional(pool)
        .await
}

/// Records whose integration row no longer exists.
pub async fn orphan_mcp_oauth_ids(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT integration_id FROM mcp_oauth \
         WHERE integration_id NOT IN (SELECT id FROM integrations)",
    )
    .fetch_all(pool)
    .await
}

pub async fn insert_mcp_oauth_state(
    pool: &SqlitePool,
    state_hash: &str,
    integration_id: &str,
    nonce_hash: &str,
    encrypted_verifier: &[u8],
    expires_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM mcp_oauth_states WHERE expires_at <= ?")
        .bind(now())
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO mcp_oauth_states \
         (state_hash, integration_id, nonce_hash, encrypted_verifier, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(state_hash)
    .bind(integration_id)
    .bind(nonce_hash)
    .bind(encrypted_verifier)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// A pending authorization state.
pub struct McpOAuthState {
    pub integration_id: String,
    pub nonce_hash: String,
    pub encrypted_verifier: Vec<u8>,
    pub expires_at: i64,
}

type StateRow = (String, String, Vec<u8>, i64);

fn state_from(row: Option<StateRow>) -> Option<McpOAuthState> {
    row.map(
        |(integration_id, nonce_hash, encrypted_verifier, expires_at)| McpOAuthState {
            integration_id,
            nonce_hash,
            encrypted_verifier,
            expires_at,
        },
    )
}

/// Reads a state without consuming it.
pub async fn peek_mcp_oauth_state(
    pool: &SqlitePool,
    state_hash: &str,
) -> Result<Option<McpOAuthState>, sqlx::Error> {
    let row: Option<StateRow> = sqlx::query_as(
        "SELECT integration_id, nonce_hash, encrypted_verifier, expires_at \
         FROM mcp_oauth_states WHERE state_hash = ?",
    )
    .bind(state_hash)
    .fetch_optional(pool)
    .await?;
    Ok(state_from(row))
}

/// Atomically removes the state so a callback can be replayed at most once.
pub async fn take_mcp_oauth_state(
    pool: &SqlitePool,
    state_hash: &str,
) -> Result<Option<McpOAuthState>, sqlx::Error> {
    let row: Option<StateRow> = sqlx::query_as(
        "DELETE FROM mcp_oauth_states WHERE state_hash = ? \
         RETURNING integration_id, nonce_hash, encrypted_verifier, expires_at",
    )
    .bind(state_hash)
    .fetch_optional(pool)
    .await?;
    Ok(state_from(row))
}
