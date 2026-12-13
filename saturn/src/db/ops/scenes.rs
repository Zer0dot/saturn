use super::{create_message, new_id};
use crate::db::{Message, MessageSender, MessageType, Urgency};
use sqlx::SqlitePool;

#[derive(serde::Serialize, sqlx::FromRow)]
pub(crate) struct Scene {
    pub scene_id: String,
    pub agent_id: String,
    pub agent_title: String,
    pub title: String,
    pub revision: i64,
    pub source: String,
}

pub(crate) async fn scene(pool: &SqlitePool, agent: &str, id: &str) -> sqlx::Result<Option<Scene>> {
    sqlx::query_as("SELECT s.scene_id, s.agent_id, a.title AS agent_title, s.title, s.revision, s.source FROM scenes s JOIN agents a ON a.id=s.agent_id WHERE s.agent_id=? AND s.scene_id=?")
        .bind(agent).bind(id).fetch_optional(pool).await
}

pub(crate) async fn publish_scene(
    pool: &SqlitePool,
    agent: &str,
    id: Option<String>,
    title: &str,
    source: &str,
) -> sqlx::Result<Option<(String, i64)>> {
    let sql = if id.is_some() {
        "UPDATE scenes SET title=?3, source=?4, revision=revision+1
         WHERE scene_id=?1 AND agent_id=?2 AND EXISTS (
            SELECT 1 FROM agents WHERE id=?2 AND status!='terminated' AND ephemeral_parent_id IS NULL)
         RETURNING scene_id, revision"
    } else {
        "INSERT INTO scenes (scene_id, agent_id, title, revision, source)
         SELECT ?1, ?2, ?3, 1, ?4 FROM agents
         WHERE id=?2 AND status!='terminated' AND ephemeral_parent_id IS NULL
         RETURNING scene_id, revision"
    };
    sqlx::query_as(sql)
        .bind(id.unwrap_or_else(new_id))
        .bind(agent)
        .bind(title)
        .bind(source)
        .fetch_optional(pool)
        .await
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
        WHERE s.scene_id=? AND a.id=? AND s.revision=? AND a.status!='terminated' AND a.ephemeral_parent_id IS NULL)")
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
