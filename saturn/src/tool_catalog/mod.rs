//! Immutable executable packages. The catalog and pins resolve in `us` (or in
//! `main` on single-file installs); ranking evidence **always** lives in `main`.
mod curation;
mod notices;
mod package;
mod schema;
#[cfg(target_os = "linux")]
mod snapshot;
pub use curation::{change_pin, recommend, Actor, Notice, PinAction};
pub use notices::drain_notices;
pub use package::{Manifest, Package, PackageFile, Requirements};
pub use schema::{file_references, validate_value};

use crate::config::BashConfig;
use crate::tools::{protected::ProtectedPaths, sandbox::SandboxPolicy};
use serde::Serialize;
use serde_json::Value;
use sqlx::{sqlite::SqliteRow, QueryBuilder, Row, Sqlite, SqlitePool};
use std::path::Path;

const IDLE_SECONDS: i64 = 14 * 24 * 3600;
// Longer than the gateway's hard wall deadline, including its action broker.
// Process death or cancellation cannot leak a reference indefinitely.
const INVOCATION_HOLD: i64 = 3600;
#[cfg(target_os = "linux")]
const STORE_BYTES: i64 = 128 * 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_NAMES: i64 = 65_536;
const SUMMARY: &str =
    "p.name,p.revision,p.description,p.input_schema,p.requirements,p.forked_from,p.fork_revision";
const LIVE: &str = "p.archive IS NOT NULL AND (p.idle_since > unixepoch()-?
    OR EXISTS (SELECT 1 FROM tool_pins h WHERE h.revision=p.revision))";
fn db(e: sqlx::Error) -> String {
    format!("tool catalog: {e}")
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolSummary {
    pub name: String,
    pub revision: String,
    pub description: String,
    pub input_schema: Value,
    pub requirements: Requirements,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_revision: Option<String>,
}
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PinSummary {
    pub name: String,
    pub revision: String,
    pub description: String,
}

fn summary(r: SqliteRow) -> Result<ToolSummary, String> {
    Ok(ToolSummary {
        name: r.try_get("name").map_err(db)?,
        revision: r.try_get("revision").map_err(db)?,
        description: r.try_get("description").map_err(db)?,
        input_schema: serde_json::from_str(r.try_get("input_schema").map_err(db)?)
            .map_err(|e| e.to_string())?,
        requirements: serde_json::from_str(r.try_get("requirements").map_err(db)?)
            .map_err(|e| e.to_string())?,
        forked_from: r.try_get("forked_from").map_err(db)?,
        fork_revision: r.try_get("fork_revision").map_err(db)?,
    })
}

#[allow(clippy::too_many_arguments)] // All filesystem boundary inputs belong to the caller.
pub async fn save(
    pool: &SqlitePool,
    actor: Actor<'_>,
    config: &BashConfig,
    sandbox: &SandboxPolicy,
    protected: &ProtectedPaths,
    workspace: &Path,
    directory: &Path,
    forked_from: Option<&str>,
) -> Result<ToolSummary, String> {
    #[cfg(target_os = "linux")]
    {
        let (workspace, directory, sandbox, protected) = (
            workspace.to_owned(),
            directory.to_owned(),
            sandbox.clone(),
            protected.clone(),
        );
        // The worker mount may have a different procfs/PID namespace. Pin our
        // own FD directory, used only to reopen checked O_PATH descriptors.
        let descriptors = std::fs::File::open("/proc/self/fd").map_err(|e| e.to_string())?;
        let files = crate::tools::agent_fs::with_agent_fs_config(config, move || {
            snapshot::read(&workspace, &directory, &sandbox, &protected, &descriptors)
        })
        .await??;
        let (m, archive, revision) = tokio::task::spawn_blocking(move || package::archive(files))
            .await
            .map_err(|e| e.to_string())??;
        publish(pool, actor, m, archive, revision, forked_from).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            pool,
            actor,
            config,
            sandbox,
            protected,
            workspace,
            directory,
            forked_from,
        );
        Err("saving tools requires the managed Linux filesystem boundary".into())
    }
}

#[cfg(target_os = "linux")]
async fn publish(
    pool: &SqlitePool,
    actor: Actor<'_>,
    m: Manifest,
    archive: Vec<u8>,
    revision: String,
    forked_from: Option<&str>,
) -> Result<ToolSummary, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    actor.target_on(&mut tx).await?;
    let fork_revision = if let Some(name) = forked_from {
        let query = format!("SELECT p.revision FROM tool_packages p WHERE p.name=? AND {LIVE}");
        Some(
            sqlx::query_scalar::<_, String>(&query)
                .bind(name)
                .bind(IDLE_SECONDS)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?
                .ok_or("unknown or expired parent tool")?,
        )
    } else {
        None
    };
    let collision: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_packages WHERE name=?)")
            .bind(&m.name)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if collision {
        return Err(
            "tool name already published; save improvements under a new name with forked_from"
                .into(),
        );
    }
    let (count, bytes): (i64, i64) =
        sqlx::query_as("SELECT COUNT(*),COALESCE(SUM(length(archive)),0) FROM tool_packages")
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if count >= MAX_NAMES || bytes > STORE_BYTES - archive.len() as i64 {
        return Err("tool catalog capacity reached".into());
    }
    sqlx::query(
        "INSERT INTO tool_packages (name,revision,description,input_schema,requirements,
         forked_from,fork_revision,idle_since,archive) VALUES(?,?,?,?,?,?,?,unixepoch(),?)",
    )
    .bind(&m.name)
    .bind(&revision)
    .bind(&m.description)
    .bind(m.input_schema.to_string())
    .bind(serde_json::to_string(&m.requirements).map_err(|e| e.to_string())?)
    .bind(forked_from)
    .bind(&fork_revision)
    .bind(archive)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(ToolSummary {
        name: m.name,
        revision,
        description: m.description,
        input_schema: m.input_schema,
        requirements: m.requirements,
        forked_from: forked_from.map(str::to_owned),
        fork_revision,
    })
}

pub async fn browse(
    pool: &SqlitePool,
    query: &str,
    limit: usize,
) -> Result<Vec<ToolSummary>, String> {
    if query.len() > 256 {
        return Err("search query exceeds 256 bytes".into());
    }
    // Rank in SQL and fetch only the winning metadata. No archives, raw
    // arguments, activity from other canvases, or unbounded result streams.
    let mut q = QueryBuilder::<Sqlite>::new(format!(
        "SELECT {SUMMARY},COALESCE(u.successes,0) AS uses, 0"
    ));
    let words = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(8)
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    for w in &words {
        q.push(" + (CASE WHEN instr(p.name,")
            .push_bind(w)
            .push(")>0 THEN 4 ELSE 0 END) + (CASE WHEN instr(lower(p.description),")
            .push_bind(w)
            .push(")>0 THEN 1 ELSE 0 END)");
    }
    q.push(" AS relevance FROM tool_packages p LEFT JOIN main.tool_local_uses u ON u.revision=p.revision WHERE ");
    // LIVE has one positional placeholder; keep all bindings in SQL order.
    let (before, after) = LIVE.split_once('?').unwrap();
    q.push(before).push_bind(IDLE_SECONDS).push(after);
    if !words.is_empty() {
        q.push(" AND relevance>0");
    }
    q.push(
        " ORDER BY relevance DESC,(json_extract(p.requirements,'$.platform') IS NULL
        OR json_extract(p.requirements,'$.platform') IN (",
    )
    .push_bind(std::env::consts::OS)
    .push(",")
    .push_bind(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
    .push(")) DESC,uses DESC,json_array_length(p.requirements,'$.dependencies'),p.name LIMIT ")
    .push_bind(limit.clamp(1, 8) as i64);
    q.build()
        .fetch_all(pool)
        .await
        .map_err(db)?
        .into_iter()
        .map(summary)
        .collect()
}

pub struct Invocation {
    pub package: Package,
}

/// Read-only view of a live package; unlike [`resolve`] it takes no hold.
pub async fn inspect(pool: &SqlitePool, name: &str) -> Result<Package, String> {
    let query = format!(
        "SELECT revision,archive FROM tool_packages p WHERE p.name=? AND {LIVE} AND length(archive)<=?"
    );
    let (revision, archive): (String, Vec<u8>) = sqlx::query_as(&query)
        .bind(name)
        .bind(IDLE_SECONDS)
        .bind(package::MAX_ARCHIVE as i64)
        .fetch_optional(pool)
        .await
        .map_err(db)?
        .ok_or("unknown, expired, or oversized tool")?;
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || package::decode(&archive, revision, &name))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn resolve(pool: &SqlitePool, name: &str) -> Result<Invocation, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    let query=format!("UPDATE tool_packages AS p SET protected_until=MAX(protected_until,unixepoch()+?) WHERE p.name=? AND {LIVE} AND length(archive)<=? RETURNING revision,archive");
    let (revision, archive): (String, Vec<u8>) = sqlx::query_as(&query)
        .bind(INVOCATION_HOLD)
        .bind(name)
        .bind(IDLE_SECONDS)
        .bind(package::MAX_ARCHIVE as i64)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or("unknown, expired, or oversized tool")?;
    tx.commit().await.map_err(db)?;
    let name = name.to_owned();
    let package = tokio::task::spawn_blocking(move || package::decode(&archive, revision, &name))
        .await
        .map_err(|e| e.to_string())??;
    Ok(Invocation { package })
}

impl Invocation {
    /// Only the gateway that validated the result marks an invocation successful.
    /// Other completions (including dropped futures) do not affect visibility.
    pub async fn finish(self, pool: &SqlitePool, success: bool) -> Result<(), String> {
        if !success {
            return Ok(());
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let update = sqlx::query(
            "UPDATE tool_packages SET idle_since=MAX(idle_since,unixepoch())
             WHERE revision=? AND archive IS NOT NULL",
        )
        .bind(&self.package.revision)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if update.rows_affected() != 1 {
            return Err("invocation outlived its package hold".into());
        }
        sqlx::query(
            "INSERT INTO main.tool_local_uses (revision,successes) VALUES (?,1)
             ON CONFLICT(revision) DO UPDATE SET successes=MIN(successes+1,2147483647)",
        )
        .bind(&self.package.revision)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }
}

/// A replaced canvas DB or interrupted termination may no longer own a pin.
/// Reconcile only this canvas; peers have independent `main.agents` tables.
pub async fn detach_inactive(pool: &SqlitePool, canvas: &str) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "DELETE FROM tool_pins WHERE canvas=? AND NOT EXISTS (
        SELECT 1 FROM main.agents a WHERE a.id=tool_pins.agent
        AND a.status!='terminated' AND a.ephemeral_parent_id IS NULL)",
    )
    .bind(canvas)
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
}

pub async fn pins(pool: &SqlitePool, canvas: &str, agent: &str) -> Result<Vec<PinSummary>, String> {
    sqlx::query_as(
        "SELECT p.name,p.revision,p.description FROM tool_pins h
         JOIN tool_packages p ON p.revision=h.revision WHERE h.canvas=? AND h.agent=? ORDER BY p.name",
    ).bind(canvas).bind(agent).fetch_all(pool).await.map_err(db)
}

/// Leave only a name/revision tombstone: original references and fork lineage
/// can never be redirected to new code, even after an idle package expires.
pub async fn reclaim(pool: &SqlitePool) -> Result<u64, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    let cleared = sqlx::query(
        "UPDATE tool_packages AS p SET archive=NULL,description='',input_schema='{}',requirements='{}'
         WHERE p.archive IS NOT NULL AND p.idle_since<=unixepoch()-? AND p.protected_until<=unixepoch()
         AND NOT EXISTS(SELECT 1 FROM tool_pins h WHERE h.revision=p.revision)",
    ).bind(IDLE_SECONDS).execute(&mut *tx).await.map_err(db)?;
    sqlx::query(
        "DELETE FROM main.tool_local_uses WHERE NOT EXISTS (SELECT 1 FROM tool_packages p
        WHERE p.revision=tool_local_uses.revision AND p.archive IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)?;
    Ok(cleared.rows_affected())
}
