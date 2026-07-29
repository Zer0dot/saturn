use crate::db::models::*;
use sqlx::SqlitePool;

use super::now;

/// Fetch the current GitHub App installation, if any. At most one row exists.
pub async fn get_github_installation(
    pool: &SqlitePool,
) -> Result<Option<GithubInstallation>, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            i64,
            String,
            Option<String>,
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            i64,
        ),
    >(
        "SELECT installation_id, account_login, account_type, app_slug, bot_login, \
                bot_user_id, repository_selection, connected_by_user_id, created_at \
         FROM github_installation WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(
            installation_id,
            account_login,
            account_type,
            app_slug,
            bot_login,
            bot_user_id,
            repository_selection,
            connected_by_user_id,
            created_at,
        )| GithubInstallation {
            installation_id,
            account_login,
            account_type,
            app_slug,
            bot_login,
            bot_user_id,
            repository_selection,
            connected_by_user_id,
            created_at,
        },
    ))
}

/// Insert or replace the GitHub App installation; returns the saved row.
#[allow(clippy::too_many_arguments)]
pub async fn save_github_installation(
    pool: &SqlitePool,
    installation_id: i64,
    account_login: &str,
    account_type: Option<&str>,
    app_slug: &str,
    bot_login: &str,
    bot_user_id: Option<i64>,
    repository_selection: Option<&str>,
    connected_by_user_id: Option<&str>,
) -> Result<GithubInstallation, sqlx::Error> {
    let created_at = now();
    sqlx::query(
        "INSERT OR REPLACE INTO github_installation \
         (id, installation_id, account_login, account_type, app_slug, bot_login, \
          bot_user_id, repository_selection, connected_by_user_id, created_at) \
         VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(installation_id)
    .bind(account_login)
    .bind(account_type)
    .bind(app_slug)
    .bind(bot_login)
    .bind(bot_user_id)
    .bind(repository_selection)
    .bind(connected_by_user_id)
    .bind(created_at)
    .execute(pool)
    .await?;

    Ok(GithubInstallation {
        installation_id,
        account_login: account_login.to_string(),
        account_type: account_type.map(String::from),
        app_slug: app_slug.to_string(),
        bot_login: bot_login.to_string(),
        bot_user_id,
        repository_selection: repository_selection.map(String::from),
        connected_by_user_id: connected_by_user_id.map(String::from),
        created_at,
    })
}

/// Clears the GitHub App installation, repo pool, and per-agent extras.
/// Idempotent, local-only — does not uninstall the App on GitHub.
pub async fn clear_github_installation(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_installation WHERE id = 1")
        .execute(pool)
        .await?;
    clear_repo_pool(pool).await?;
    sqlx::query("DELETE FROM github_agent_repo")
        .execute(pool)
        .await?;
    Ok(())
}

/// Refresh the GitHub-derived installation fields from a live listing;
/// preserves connected_by, bot identity, and created_at. No-op without a row.
pub async fn update_github_installation_meta(
    pool: &SqlitePool,
    account_login: &str,
    account_type: Option<&str>,
    repository_selection: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE github_installation SET account_login = ?, account_type = ?, \
         repository_selection = ? WHERE id = 1",
    )
    .bind(account_login)
    .bind(account_type)
    .bind(repository_selection)
    .execute(pool)
    .await?;
    Ok(())
}

/// Refresh the App owner captured at provision time (App transferred on
/// GitHub). No-op without a registration row.
pub async fn update_github_app_owner_login(
    pool: &SqlitePool,
    owner_login: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE github_app SET owner_login = ? WHERE id = 1")
        .bind(owner_login)
        .execute(pool)
        .await?;
    Ok(())
}

/// Fetches this instance's GitHub App registration (at most one row).
/// Returns encrypted blobs verbatim; decryption happens elsewhere.
pub async fn get_github_app(pool: &SqlitePool) -> Result<Option<GithubApp>, sqlx::Error> {
    let row = sqlx::query_as::<
        _,
        (
            i64,
            String,
            Option<String>,
            Vec<u8>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
        ),
    >(
        "SELECT app_id, slug, client_id, enc_private_key, enc_client_secret, \
                enc_webhook_secret, source, owner_login, connected_by_user_id, created_at \
         FROM github_app WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(
            app_id,
            slug,
            client_id,
            enc_private_key,
            enc_client_secret,
            enc_webhook_secret,
            source,
            owner_login,
            connected_by_user_id,
            created_at,
        )| GithubApp {
            app_id,
            slug,
            client_id,
            enc_private_key,
            enc_client_secret,
            enc_webhook_secret,
            source,
            owner_login,
            connected_by_user_id,
            created_at,
        },
    ))
}

/// Insert/replace this instance's GitHub App registration; caller passes
/// already-encrypted blobs.
#[allow(clippy::too_many_arguments)]
pub async fn save_github_app(
    pool: &SqlitePool,
    app_id: i64,
    slug: &str,
    client_id: Option<&str>,
    enc_private_key: &[u8],
    enc_client_secret: Option<&[u8]>,
    enc_webhook_secret: Option<&[u8]>,
    source: Option<&str>,
    owner_login: Option<&str>,
    connected_by_user_id: Option<&str>,
) -> Result<GithubApp, sqlx::Error> {
    let created_at = now();
    sqlx::query(
        "INSERT OR REPLACE INTO github_app \
         (id, app_id, slug, client_id, enc_private_key, enc_client_secret, \
          enc_webhook_secret, source, owner_login, connected_by_user_id, created_at) \
         VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(app_id)
    .bind(slug)
    .bind(client_id)
    .bind(enc_private_key)
    .bind(enc_client_secret)
    .bind(enc_webhook_secret)
    .bind(source)
    .bind(owner_login)
    .bind(connected_by_user_id)
    .bind(created_at)
    .execute(pool)
    .await?;

    Ok(GithubApp {
        app_id,
        slug: slug.to_string(),
        client_id: client_id.map(String::from),
        enc_private_key: enc_private_key.to_vec(),
        enc_client_secret: enc_client_secret.map(<[u8]>::to_vec),
        enc_webhook_secret: enc_webhook_secret.map(<[u8]>::to_vec),
        source: source.map(String::from),
        owner_login: owner_login.map(String::from),
        connected_by_user_id: connected_by_user_id.map(String::from),
        created_at,
    })
}

/// Forgets this instance's GitHub App registration. Idempotent, local-only —
/// doesn't delete the App on GitHub.
pub async fn clear_github_app(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_app WHERE id = 1")
        .execute(pool)
        .await?;
    Ok(())
}

/// Fetches the stored GitHub PAT, if any. At most one row exists.
pub async fn get_github_pat(pool: &SqlitePool) -> Result<Option<GithubPat>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Vec<u8>, String, Option<i64>, i64, Option<String>, i64)>(
        "SELECT enc_token, login, user_id, active, connected_by_user_id, created_at \
         FROM github_pat WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(
        |(enc_token, login, user_id, active, connected_by_user_id, created_at)| GithubPat {
            enc_token,
            login,
            user_id,
            active: active != 0,
            connected_by_user_id,
            created_at,
        },
    ))
}

/// Insert or replace the GitHub PAT (caller passes the encrypted token);
/// saving activates it — a fresh token is meant to be used.
pub async fn save_github_pat(
    pool: &SqlitePool,
    enc_token: &[u8],
    login: &str,
    user_id: Option<i64>,
    connected_by_user_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR REPLACE INTO github_pat \
         (id, enc_token, login, user_id, active, connected_by_user_id, created_at) \
         VALUES (1, ?, ?, ?, 1, ?, ?)",
    )
    .bind(enc_token)
    .bind(login)
    .bind(user_id)
    .bind(connected_by_user_id)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(())
}

/// Flips which credential agents use (true = PAT, false = App). No-op
/// without a stored PAT.
pub async fn set_github_pat_active(pool: &SqlitePool, active: bool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE github_pat SET active = ? WHERE id = 1")
        .bind(active as i64)
        .execute(pool)
        .await?;
    Ok(())
}

/// Refresh the token owner's identity from a live `GET /user` (login rename).
pub async fn update_github_pat_identity(
    pool: &SqlitePool,
    login: &str,
    user_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE github_pat SET login = ?, user_id = ? WHERE id = 1")
        .bind(login)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Forgets the stored PAT. Idempotent; auth falls back to the App (if any).
pub async fn clear_github_pat(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_pat WHERE id = 1")
        .execute(pool)
        .await?;
    Ok(())
}

/// Fetches the canvas repo pool; empty means "inherit full installation", not "no repos".
pub async fn get_repo_pool(pool: &SqlitePool) -> Result<Vec<GithubRepo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT repo_id, repo_full_name FROM github_repo_pool ORDER BY repo_full_name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, full_name)| GithubRepo { id, full_name })
        .collect())
}

/// Replaces the canvas repo pool with `repos` (atomic); empty slice restores
/// the "inherit full installation" default.
pub async fn set_repo_pool(pool: &SqlitePool, repos: &[GithubRepo]) -> Result<(), sqlx::Error> {
    let added_at = now();
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM github_repo_pool")
        .execute(&mut *tx)
        .await?;
    for repo in repos {
        sqlx::query(
            "INSERT OR REPLACE INTO github_repo_pool (repo_id, repo_full_name, added_at) \
             VALUES (?, ?, ?)",
        )
        .bind(repo.id)
        .bind(&repo.full_name)
        .bind(added_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Clear the canvas repo pool. Idempotent.
pub async fn clear_repo_pool(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_repo_pool")
        .execute(pool)
        .await?;
    Ok(())
}

/// Fetches an agent's repo extras — repos granted on top of the canvas pool.
pub async fn get_agent_repo_extras(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<GithubRepo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT repo_id, repo_full_name FROM github_agent_repo \
         WHERE agent_id = ? ORDER BY repo_full_name",
    )
    .bind(agent_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, full_name)| GithubRepo { id, full_name })
        .collect())
}

/// Drops per-agent extras not in `valid_ids` (self-heals repos uninstalled
/// after grant — a stale extra strands the agent's scoped-token mint).
/// Empty `valid_ids` clears all extras.
pub async fn prune_agent_extras_to_universe(
    pool: &SqlitePool,
    valid_ids: &[i64],
) -> Result<(), sqlx::Error> {
    if valid_ids.is_empty() {
        sqlx::query("DELETE FROM github_agent_repo")
            .execute(pool)
            .await?;
        return Ok(());
    }
    let placeholders = vec!["?"; valid_ids.len()].join(",");
    let sql = format!("DELETE FROM github_agent_repo WHERE repo_id NOT IN ({placeholders})");
    let mut q = sqlx::query(&sql);
    for id in valid_ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;
    Ok(())
}

/// Grant a repo to an agent. Idempotent (re-granting the same repo is a no-op).
pub async fn add_agent_repo_extra(
    pool: &SqlitePool,
    agent_id: &str,
    repo: &GithubRepo,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT OR REPLACE INTO github_agent_repo (agent_id, repo_id, repo_full_name, added_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(repo.id)
    .bind(&repo.full_name)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(())
}
