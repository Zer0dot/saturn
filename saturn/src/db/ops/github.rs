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

/// Clears the GitHub App installation, and this canvas's repo pool and
/// per-agent extras. The canvas's recorded mode survives, narrowed: `All`
/// stays `All`, anything else (a selection whose repositories are gone, an
/// unreadable record, rows never recorded) becomes `None`, so reconnecting
/// never widens it. With no installation to record it under, the narrowed
/// `None` is kept under [`NO_INSTALLATION`], which every connection reads
/// as replaced. Only a canvas that recorded nothing starts over. Other
/// canvases drop theirs when they next read them under a different
/// installation. Idempotent, local-only — does not uninstall the App on
/// GitHub.
pub async fn clear_github_installation(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let installation: Option<i64> =
        sqlx::query_scalar("SELECT installation_id FROM github_installation WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?;
    let raw = read_stamp_in(&mut tx).await?;
    let had_rows = !pool_rows_in(&mut tx).await?.is_empty();
    sqlx::query("DELETE FROM github_installation WHERE id = 1")
        .execute(&mut *tx)
        .await?;
    clear_scope_in(&mut tx).await?;
    let known = installation.unwrap_or(NO_INSTALLATION);
    let kept = match raw.map(|raw| serde_json::from_str::<ScopeStamp>(&raw)) {
        Some(Ok(stamp)) => Some((
            stamp.installation_id,
            match stamp.mode {
                RepoPoolMode::All => RepoPoolMode::All,
                RepoPoolMode::Selected | RepoPoolMode::None => RepoPoolMode::None,
            },
        )),
        Some(Err(_)) => Some((known, RepoPoolMode::None)),
        None if had_rows => Some((known, RepoPoolMode::None)),
        None => None,
    };
    match kept {
        Some((installation_id, mode)) => write_stamp_in(&mut tx, installation_id, mode).await?,
        None => {
            sqlx::query("DELETE FROM settings WHERE key = ?")
                .bind(REPO_SCOPE_KEY)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await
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

/// Raw pool rows; [`get_repo_scope`] says whether they apply.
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

/// Replaces the raw pool rows, leaving the recorded scope alone; a canvas
/// with none recorded adopts non-empty rows under the current installation.
/// Product writes go through [`set_repo_scope`].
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

/// Raw extra row insert, bypassing the installation check; product grants go
/// through [`grant_agent_repo`]. Idempotent.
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

/// `settings` key recording which installation this canvas's pool and agent
/// grants belong to, and the pool's mode: `{"installation_id", "mode"}`.
pub const REPO_SCOPE_KEY: &str = "github_repo_scope";

/// Installation id for a record kept while nothing is connected. GitHub
/// installation ids are positive, so every connection reads it as replaced.
const NO_INSTALLATION: i64 = 0;

#[derive(serde::Serialize, serde::Deserialize)]
struct ScopeStamp {
    installation_id: i64,
    mode: RepoPoolMode,
}

enum Stamp {
    Current(RepoPoolMode),
    /// Recorded under another installation, with the mode it had there.
    Stale(RepoPoolMode),
    /// Present but unreadable: the mode is unknown.
    Unreadable,
    Absent,
}

fn stamp_state(raw: Option<String>, installation_id: i64) -> Stamp {
    match raw.map(|raw| serde_json::from_str::<ScopeStamp>(&raw)) {
        None => Stamp::Absent,
        Some(Ok(stamp)) if stamp.installation_id == installation_id => Stamp::Current(stamp.mode),
        Some(Ok(stamp)) => Stamp::Stale(stamp.mode),
        Some(Err(_)) => Stamp::Unreadable,
    }
}

/// Mode with nothing recorded for the current installation: the default
/// canvas keeps full-installation scope, any other canvas starts with none.
fn fresh_mode(default_canvas: bool) -> RepoPoolMode {
    if default_canvas {
        RepoPoolMode::All
    } else {
        RepoPoolMode::None
    }
}

async fn read_stamp_in(conn: &mut sqlx::SqliteConnection) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(REPO_SCOPE_KEY)
        .fetch_optional(conn)
        .await
}

async fn write_stamp_in(
    conn: &mut sqlx::SqliteConnection,
    installation_id: i64,
    mode: RepoPoolMode,
) -> Result<(), sqlx::Error> {
    let value = serde_json::to_string(&ScopeStamp {
        installation_id,
        mode,
    })
    .expect("scope stamp serializes");
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(REPO_SCOPE_KEY)
        .bind(value)
        .execute(conn)
        .await?;
    Ok(())
}

/// `installation_id` is still the connected installation. Every scope
/// write checks this inside its transaction: a caller that read the
/// installation before another was connected must not wipe or restamp the
/// new installation's pool.
async fn still_connected_in(
    conn: &mut sqlx::SqliteConnection,
    installation_id: i64,
) -> Result<bool, sqlx::Error> {
    let current: Option<i64> =
        sqlx::query_scalar("SELECT installation_id FROM github_installation WHERE id = 1")
            .fetch_optional(conn)
            .await?;
    Ok(current == Some(installation_id))
}

async fn clear_scope_in(conn: &mut sqlx::SqliteConnection) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM github_repo_pool")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM github_agent_repo")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn pool_rows_in(conn: &mut sqlx::SqliteConnection) -> Result<Vec<GithubRepo>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT repo_id, repo_full_name FROM github_repo_pool ORDER BY repo_full_name",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, full_name)| GithubRepo { id, full_name })
        .collect())
}

/// Brings this canvas's recorded scope up to `installation_id` and returns
/// its mode: rows from another installation are dropped (only the default
/// canvas's `All` carries over; anything else becomes `None`), unrecorded
/// rows are adopted. An unreadable record never widens: its rows stay the selection,
/// and with none the canvas covers nothing. `None`, with nothing written, if
/// `installation_id` is no longer the connected installation. Run inside a
/// write transaction.
async fn current_mode_in(
    conn: &mut sqlx::SqliteConnection,
    installation_id: i64,
    default_canvas: bool,
) -> Result<Option<RepoPoolMode>, sqlx::Error> {
    if !still_connected_in(conn, installation_id).await? {
        return Ok(None);
    }
    let raw = read_stamp_in(conn).await?;
    let mode = match stamp_state(raw, installation_id) {
        Stamp::Current(mode) => return Ok(Some(mode)),
        Stamp::Stale(previous) => {
            clear_scope_in(conn).await?;
            // Never widens: only a default canvas that chose `all` keeps it;
            // a selection (its repositories gone with the old installation)
            // and every other canvas cover none.
            if default_canvas && previous == RepoPoolMode::All {
                RepoPoolMode::All
            } else {
                RepoPoolMode::None
            }
        }
        Stamp::Absent if pool_rows_in(conn).await?.is_empty() => fresh_mode(default_canvas),
        Stamp::Unreadable if pool_rows_in(conn).await?.is_empty() => RepoPoolMode::None,
        Stamp::Absent | Stamp::Unreadable => RepoPoolMode::Selected,
    };
    write_stamp_in(conn, installation_id, mode).await?;
    Ok(Some(mode))
}

async fn scope_in(
    conn: &mut sqlx::SqliteConnection,
    mode: RepoPoolMode,
) -> Result<RepoScope, sqlx::Error> {
    let repos = match mode {
        RepoPoolMode::Selected => pool_rows_in(conn).await?,
        RepoPoolMode::All | RepoPoolMode::None => Vec::new(),
    };
    Ok(RepoScope { mode, repos })
}

/// This canvas's repo pool under installation `installation_id`. Rows
/// recorded under another installation are dropped first; a canvas with
/// nothing recorded is `All` on the default canvas, else `None`. If another
/// installation was connected since the caller read `installation_id`,
/// nothing is written and the scope is `None`.
pub async fn get_repo_scope(
    pool: &SqlitePool,
    installation_id: i64,
    default_canvas: bool,
) -> Result<RepoScope, sqlx::Error> {
    let none = RepoScope {
        mode: RepoPoolMode::None,
        repos: Vec::new(),
    };
    let mut conn = pool.acquire().await?;
    if !still_connected_in(&mut conn, installation_id).await? {
        return Ok(none);
    }
    let raw = read_stamp_in(&mut conn).await?;
    match stamp_state(raw, installation_id) {
        Stamp::Current(mode) => return scope_in(&mut conn, mode).await,
        Stamp::Absent if pool_rows_in(&mut conn).await?.is_empty() => {
            return Ok(RepoScope {
                mode: fresh_mode(default_canvas),
                repos: Vec::new(),
            })
        }
        Stamp::Absent | Stamp::Stale(_) | Stamp::Unreadable => {}
    }
    drop(conn);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(mode) = current_mode_in(&mut tx, installation_id, default_canvas).await? else {
        return Ok(none);
    };
    let scope = scope_in(&mut tx, mode).await?;
    tx.commit().await?;
    Ok(scope)
}

/// Records this canvas's pool under `installation_id`: `repos` for
/// `Selected` (none left is `None`), no rows otherwise. Agent grants from
/// another installation are dropped; current ones are kept. `false`, with
/// nothing written, if `installation_id` is no longer the connected
/// installation.
#[must_use = "false means another installation is connected and nothing was written"]
pub async fn set_repo_scope(
    pool: &SqlitePool,
    installation_id: i64,
    mode: RepoPoolMode,
    repos: &[GithubRepo],
) -> Result<bool, sqlx::Error> {
    let mode = match mode {
        RepoPoolMode::Selected if repos.is_empty() => RepoPoolMode::None,
        mode => mode,
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !still_connected_in(&mut tx, installation_id).await? {
        return Ok(false);
    }
    let raw = read_stamp_in(&mut tx).await?;
    if matches!(stamp_state(raw, installation_id), Stamp::Stale(_)) {
        clear_scope_in(&mut tx).await?;
    }
    sqlx::query("DELETE FROM github_repo_pool")
        .execute(&mut *tx)
        .await?;
    if mode == RepoPoolMode::Selected {
        let added_at = now();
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
    }
    write_stamp_in(&mut tx, installation_id, mode).await?;
    tx.commit().await?;
    Ok(true)
}

/// Drops pool rows and agent grants outside `universe` (the installation's
/// repositories); a `Selected` pool left empty becomes `None`. `None`, with
/// nothing written, if `installation_id` is no longer the connected
/// installation.
pub async fn prune_repo_scope(
    pool: &SqlitePool,
    installation_id: i64,
    default_canvas: bool,
    universe: &[i64],
) -> Result<Option<RepoScope>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(mut mode) = current_mode_in(&mut tx, installation_id, default_canvas).await? else {
        return Ok(None);
    };
    for table in ["github_repo_pool", "github_agent_repo"] {
        let placeholders = vec!["?"; universe.len()].join(",");
        let sql = if universe.is_empty() {
            format!("DELETE FROM {table}")
        } else {
            format!("DELETE FROM {table} WHERE repo_id NOT IN ({placeholders})")
        };
        let mut query = sqlx::query(&sql);
        for id in universe {
            query = query.bind(id);
        }
        query.execute(&mut *tx).await?;
    }
    if mode == RepoPoolMode::Selected && pool_rows_in(&mut tx).await?.is_empty() {
        mode = RepoPoolMode::None;
        write_stamp_in(&mut tx, installation_id, mode).await?;
    }
    let scope = scope_in(&mut tx, mode).await?;
    tx.commit().await?;
    Ok(Some(scope))
}

/// Grants `repo` to one agent under installation `installation_id`, after
/// dropping this canvas's pool and grants from any other installation.
/// `false`, with nothing written, if `installation_id` is no longer the
/// connected installation.
#[must_use = "false means another installation is connected and nothing was granted"]
pub async fn grant_agent_repo(
    pool: &SqlitePool,
    installation_id: i64,
    default_canvas: bool,
    agent_id: &str,
    repo: &GithubRepo,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if current_mode_in(&mut tx, installation_id, default_canvas)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    sqlx::query(
        "INSERT OR REPLACE INTO github_agent_repo (agent_id, repo_id, repo_full_name, added_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(repo.id)
    .bind(&repo.full_name)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}
