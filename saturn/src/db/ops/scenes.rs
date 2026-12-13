use super::{create_message, new_id};
use crate::db::{Message, MessageSender, MessageType, Urgency};
use serde::Serialize;
use sqlx::{types::Json, SqlitePool};

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct Scene {
    pub scene_id: String,
    pub agent_id: String,
    pub agent_title: String,
    pub title: String,
    pub revision: i64,
    pub source: String,
    pub placement: String,
    pub height: i64,
    pub status: String,
    #[sqlx(json)]
    pub resources: Vec<String>,
}

pub(crate) async fn scene(pool: &SqlitePool, agent: &str, id: &str) -> sqlx::Result<Option<Scene>> {
    sqlx::query_as("SELECT s.*, a.title AS agent_title FROM scenes s JOIN agents a ON a.id=s.agent_id WHERE s.agent_id=? AND s.scene_id=?")
        .bind(agent).bind(id).fetch_optional(pool).await
}

#[derive(Serialize, sqlx::FromRow)]
struct SceneSummary {
    scene_id: String,
    title: String,
    revision: i64,
    placement: String,
    height: i64,
    status: String,
    #[sqlx(json)]
    resources: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct SceneList {
    scenes: Vec<SceneSummary>,
}

pub(crate) async fn list_scenes(pool: &SqlitePool, agent: &str) -> sqlx::Result<SceneList> {
    let scenes = sqlx::query_as(
        "SELECT scene_id,title,revision,placement,height,status,resources
        FROM scenes WHERE agent_id=? ORDER BY position,scene_id",
    )
    .bind(agent)
    .fetch_all(pool)
    .await?;
    Ok(SceneList { scenes })
}

#[derive(Default, serde::Deserialize, PartialEq)]
pub(crate) struct ScenePatch {
    pub title: Option<String>,
    pub source: Option<String>,
    pub placement: Option<String>,
    pub height: Option<i64>,
    pub status: Option<String>,
    pub resources: Option<Vec<String>>,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct SceneReceipt {
    pub scene_id: String,
    pub title: String,
    pub revision: i64,
}

pub(crate) async fn publish_scene(
    pool: &SqlitePool,
    agent: &str,
    id: Option<String>,
    mut patch: ScenePatch,
) -> sqlx::Result<Option<SceneReceipt>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut position = None;
    if let Some(anchor) = patch.before.or(patch.after.clone()) {
        let target: Option<(String, i64)> = sqlx::query_as(
            "SELECT placement, position FROM scenes WHERE agent_id=? AND scene_id=?",
        )
        .bind(agent)
        .bind(&anchor)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((side, index)) = target else {
            return Ok(None);
        };
        if id.as_ref() == Some(&anchor) || patch.placement.as_ref().is_some_and(|p| p != &side) {
            return Ok(None);
        }
        patch.placement = Some(side);
        let slot = index + i64::from(patch.after.is_some());
        sqlx::query("UPDATE scenes SET position=position+1 WHERE agent_id=? AND position>=?")
            .bind(agent)
            .bind(slot)
            .execute(&mut *tx)
            .await?;
        position = Some(slot);
    }
    let sql = if id.is_some() {
        "UPDATE scenes SET title=coalesce(?3,title), source=coalesce(?4,source),
         placement=coalesce(?5,placement), height=coalesce(?6,height), status=coalesce(?7,status),
         resources=coalesce(?8,resources), position=coalesce(?9,position), revision=revision+1
         WHERE scene_id=?1 AND agent_id=?2 AND EXISTS (
            SELECT 1 FROM agents WHERE id=?2 AND status!='terminated' AND ephemeral_parent_id IS NULL)
         RETURNING scene_id,title,revision"
    } else {
        "INSERT INTO scenes (scene_id,agent_id,title,revision,source,placement,height,status,resources,position)
         SELECT ?1,?2,?3,1,?4,coalesce(?5,'inline'),coalesce(?6,360),coalesce(?7,'active'),coalesce(?8,'[]'),
         coalesce(?9,(SELECT coalesce(max(position),0)+1 FROM scenes WHERE agent_id=?2)) FROM agents
         WHERE id=?2 AND status!='terminated' AND ephemeral_parent_id IS NULL
         RETURNING scene_id,title,revision"
    };
    let receipt = sqlx::query_as(sql)
        .bind(id.unwrap_or_else(new_id))
        .bind(agent)
        .bind(patch.title)
        .bind(patch.source)
        .bind(patch.placement)
        .bind(patch.height)
        .bind(patch.status)
        .bind(patch.resources.map(Json))
        .bind(position)
        .fetch_optional(&mut *tx)
        .await?;
    if receipt.is_some() {
        tx.commit().await?;
    }
    Ok(receipt)
}

pub(crate) enum SceneAction {
    Delivered(Message),
    Replay,
    Conflict,
}

pub(crate) async fn send_scene_result(
    pool: &SqlitePool,
    agent: &str,
    scene: &str,
    revision: i64,
    user: &str,
    request: &str,
    payload: &str,
) -> sqlx::Result<SceneAction> {
    // Serialize revision/liveness checks with publication and inbox delivery.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: bool = sqlx::query_scalar("SELECT EXISTS(
        SELECT 1 FROM scenes s JOIN agents a ON a.id=s.agent_id
        WHERE s.scene_id=? AND a.id=? AND s.revision=? AND s.status!='removed' AND a.status!='terminated' AND a.ephemeral_parent_id IS NULL)")
        .bind(scene).bind(agent).bind(revision).fetch_one(&mut *tx).await?;
    if !current {
        return Ok(SceneAction::Conflict);
    }
    let replay: Option<bool> = sqlx::query_scalar(
        "SELECT r.scene_id=? AND r.revision=? AND m.id IS NOT NULL AND m.sender_id=? AND m.payload=?
        FROM scene_actions r LEFT JOIN messages m ON m.id=r.message_id WHERE r.request_id=?",
    )
    .bind(scene)
    .bind(revision)
    .bind(user)
    .bind(payload)
    .bind(request)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(same) = replay {
        return Ok(if same {
            SceneAction::Replay
        } else {
            SceneAction::Conflict
        });
    }
    let msg = create_message(
        &mut *tx,
        &MessageSender::User(user.to_owned()),
        agent,
        MessageType::Standard,
        Urgency::Normal,
        None,
        payload,
        None,
        None,
    )
    .await?;
    sqlx::query(
        "INSERT INTO scene_actions (request_id, scene_id, revision, message_id) VALUES (?,?,?,?)",
    )
    .bind(request)
    .bind(scene)
    .bind(revision)
    .bind(&msg.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(SceneAction::Delivered(msg))
}
