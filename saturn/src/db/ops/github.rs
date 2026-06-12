use crate::db::models::*;
use sqlx::SqlitePool;

use super::now;

// =============================================================================
// GitHub connection (singleton)
// =============================================================================

/// Fetch the current GitHub connection, if any. At most one row ever exists.
pub async fn get_github_connection(
    pool: &SqlitePool,
) -> Result<Option<GithubConnection>, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
        ),
    >(
        "SELECT access_token, scopes, github_login, github_name, github_email, \
                connected_by_user_id, created_at \
         FROM github_connection WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(
            access_token,
            scopes,
            github_login,
            github_name,
            github_email,
            connected_by_user_id,
            created_at,
        )| {
            GithubConnection {
                access_token,
                scopes,
                github_login,
                github_name,
                github_email,
                connected_by_user_id,
                created_at,
            }
        },
    ))
}

/// Insert or replace the GitHub connection. Returns the saved row (with
/// `created_at` set to now).
pub async fn save_github_connection(
    pool: &SqlitePool,
    access_token: &str,
    scopes: &str,
    github_login: &str,
    github_name: Option<&str>,
    github_email: Option<&str>,
    connected_by_user_id: Option<&str>,
) -> Result<GithubConnection, sqlx::Error> {
    let created_at = now();
    sqlx::query(
        "INSERT OR REPLACE INTO github_connection \
         (id, access_token, scopes, github_login, github_name, github_email, connected_by_user_id, created_at) \
         VALUES (1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(access_token)
    .bind(scopes)
    .bind(github_login)
    .bind(github_name)
    .bind(github_email)
    .bind(connected_by_user_id)
    .bind(created_at)
    .execute(pool)
    .await?;

    Ok(GithubConnection {
        access_token: access_token.to_string(),
        scopes: scopes.to_string(),
        github_login: github_login.to_string(),
        github_name: github_name.map(String::from),
        github_email: github_email.map(String::from),
        connected_by_user_id: connected_by_user_id.map(String::from),
        created_at,
    })
}

/// Clear the GitHub connection. Idempotent.
pub async fn clear_github_connection(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_connection WHERE id = 1")
        .execute(pool)
        .await?;
    Ok(())
}
