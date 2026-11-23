use super::{db, IDLE_SECONDS, LIVE};
use crate::db::{append_runtime_notice_on, live_tool_scout_parent, AppendedHistoryRow};
use genai::chat::ChatMessage;
use sqlx::{SqliteConnection, SqlitePool};

/// The gateway supplies actual caller identity; packages cannot choose a target.
#[derive(Clone, Copy)]
pub enum Actor<'a> {
    Agent(&'a str),
    Scout { id: &'a str, parent: &'a str },
}
impl<'a> Actor<'a> {
    pub(super) async fn target_on(self, conn: &mut SqliteConnection) -> Result<&'a str, String> {
        match self {
            Self::Agent(id) => {
                let live: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM main.agents
                    WHERE id=? AND status!='terminated' AND ephemeral_parent_id IS NULL)",
                )
                .bind(id)
                .fetch_one(conn)
                .await
                .map_err(db)?;
                if live {
                    Ok(id)
                } else {
                    Err("a live persistent caller is required".into())
                }
            }
            Self::Scout { id, parent } => {
                let actual = live_tool_scout_parent(conn, id).await.map_err(db)?;
                if actual.as_deref() == Some(parent) {
                    Ok(parent)
                } else {
                    Err("tool scout run is no longer active for this parent".into())
                }
            }
        }
    }
}

pub enum PinAction<'a> {
    Attach(&'a str),
    Detach(&'a str),
    Swap { from: &'a str, to: &'a str },
}

/// Only emit this passive history row after the mutation transaction commits.
pub struct Notice {
    pub target: String,
    pub message: ChatMessage,
    pub row: AppendedHistoryRow,
}
fn label(actor: Actor<'_>) -> &'static str {
    match actor {
        Actor::Agent(_) => "[Tool loadout]",
        Actor::Scout { .. } => "[Tool scout]",
    }
}
async fn receipt(
    conn: &mut SqliteConnection,
    actor: Actor<'_>,
    target: &str,
    detail: String,
) -> Result<Notice, String> {
    let message = ChatMessage::system(format!("{} {detail}", label(actor)));
    let row = append_runtime_notice_on(conn, target, &message)
        .await
        .map_err(db)?;
    Ok(Notice {
        target: target.to_owned(),
        message,
        row,
    })
}

pub async fn change_pin(
    pool: &SqlitePool,
    canvas: &str,
    actor: Actor<'_>,
    action: PinAction<'_>,
) -> Result<bool, String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    let target = actor.target_on(&mut tx).await?;
    let (changed, detail) = match action {
        PinAction::Detach(name) => {
            let n = sqlx::query(
                "DELETE FROM tool_pins WHERE canvas=? AND agent=?
                 AND revision=(SELECT revision FROM tool_packages WHERE name=?)",
            )
            .bind(canvas)
            .bind(target)
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            (n > 0, format!("Unpinned `{name}`"))
        }
        PinAction::Attach(name) | PinAction::Swap { to: name, .. } => {
            let sql = format!(
                "SELECT p.revision,p.forked_from,p.fork_revision
                FROM tool_packages p WHERE p.name=? AND {LIVE}"
            );
            let (revision, old_name, old_revision): (String, Option<String>, Option<String>) =
                sqlx::query_as(&sql)
                    .bind(name)
                    .bind(IDLE_SECONDS)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db)?
                    .ok_or("unknown or expired tool")?;
            let (swapped, detail) = if let PinAction::Swap { from, .. } = action {
                if old_name.as_deref() != Some(from) {
                    return Err("replacement is not a fork of the pinned tool".into());
                }
                let n =
                    sqlx::query("DELETE FROM tool_pins WHERE canvas=? AND agent=? AND revision=?")
                        .bind(canvas)
                        .bind(target)
                        .bind(old_revision)
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?
                        .rows_affected();
                if n != 1 {
                    return Err("original tool not pinned".into());
                }
                (true, format!("Swapped `{from}` for `{name}`"))
            } else {
                (false, format!("Pinned `{name}`"))
            };
            let n = sqlx::query(
                "INSERT INTO tool_pins (canvas,agent,revision) VALUES(?,?,?)
                 ON CONFLICT(canvas,agent,revision) DO NOTHING",
            )
            .bind(canvas)
            .bind(target)
            .bind(&revision)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
            (swapped || n > 0, detail)
        }
    };
    if changed {
        // Only write the database containing tool_pins in this transaction.
        // SQLite WAL commits are not atomic across attached databases.
        let queued = sqlx::query("INSERT INTO tool_pin_notices (id,canvas,agent,body,created_at)
             SELECT ?,?,?,?,unixepoch() WHERE (SELECT COUNT(*) FROM tool_pin_notices WHERE canvas=?) < 4096")
            .bind(uuid::Uuid::new_v4().to_string()).bind(canvas).bind(target)
            .bind(format!("{} {detail}",label(actor))).bind(canvas)
            .execute(&mut *tx).await.map_err(db)?;
        if queued.rows_affected() != 1 {
            return Err("tool notice queue full; try again after notice delivery".into());
        }
    }
    tx.commit().await.map_err(db)?;
    Ok(changed)
}

pub async fn recommend(
    pool: &SqlitePool,
    actor: Actor<'_>,
    name: &str,
    reason: &str,
) -> Result<Notice, String> {
    if !matches!(actor, Actor::Scout { .. }) {
        return Err("only a live tool scout can recommend to its parent".into());
    }
    let reason = reason.trim();
    if reason.is_empty()
        || reason.len() > 500
        || reason.chars().count() > 300
        || reason
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("reason must be a single line (up to 300 characters, 500 bytes)".into());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    let target = actor.target_on(&mut tx).await?;
    let sql = format!("SELECT EXISTS(SELECT 1 FROM tool_packages p WHERE p.name=? AND {LIVE})");
    let exists: bool = sqlx::query_scalar(&sql)
        .bind(name)
        .bind(IDLE_SECONDS)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    if !exists {
        return Err("unknown or expired tool".into());
    }
    let notice = receipt(
        &mut tx,
        actor,
        target,
        format!("Suggested `{name}` — {reason}"),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(notice)
}
