//! The notice outbox: while a turn runs, only its owner appends to history.
use super::history::insert_notice;
use super::{new_id, now, AppendedHistoryRow};
use crate::prefix::{notice, NoticeKind};
use genai::chat::ChatMessage;
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};

/// A notice row as stored, for the caller to emit and send.
pub type StoredNotice = (ChatMessage, AppendedHistoryRow);

/// Queues a notice and, unless the agent runs a turn, stores its whole queue
/// at once. Returns the rows stored, oldest first.
pub async fn post_notice(
    pool: &SqlitePool,
    agent_id: &str,
    kind: NoticeKind,
    body: &str,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let stored = post_notice_on(&mut tx, agent_id, kind, body).await?;
    tx.commit().await?;
    Ok(stored)
}

/// [`post_notice`] beside the change it reports. `conn` must hold the write
/// lock, or a turn could start between the status read and the insert.
pub async fn post_notice_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
    kind: NoticeKind,
    body: &str,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    sqlx::query(
        "INSERT INTO pending_notices (id, agent_id, kind, body, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(agent_id)
    .bind(kind.as_str())
    .bind(body)
    .bind(now())
    .execute(&mut *conn)
    .await?;
    if in_turn(conn, agent_id).await? {
        return Ok(Vec::new());
    }
    store_queued(conn, agent_id).await
}

/// Moves the agent's queued notices into history, oldest first. Only for the
/// owner of its running turn, at a point where a new row may follow.
pub async fn append_queued_notices(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    append_queued(pool, agent_id, true).await
}

/// [`append_queued_notices`] for after a turn: a no-op once another runs.
pub async fn append_queued_notices_if_idle(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    append_queued(pool, agent_id, false).await
}

async fn append_queued(
    pool: &SqlitePool,
    agent_id: &str,
    owns_turn: bool,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    let queued: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pending_notices WHERE agent_id = ?)")
            .bind(agent_id)
            .fetch_one(pool)
            .await?;
    if !queued {
        return Ok(Vec::new());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !owns_turn && in_turn(&mut tx, agent_id).await? {
        return Ok(Vec::new());
    }
    let stored = store_queued(&mut tx, agent_id).await?;
    tx.commit().await?;
    Ok(stored)
}

async fn in_turn(conn: &mut SqliteConnection, agent_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT status IN ('executing', 'reconnecting') FROM agents WHERE id = ?")
        .bind(agent_id)
        .fetch_one(conn)
        .await
}

async fn store_queued(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<Vec<StoredNotice>, sqlx::Error> {
    let queued: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, kind, body FROM pending_notices WHERE agent_id = ? ORDER BY seq",
    )
    .bind(agent_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut stored = Vec::with_capacity(queued.len());
    for (id, kind, body) in queued {
        let message = ChatMessage::system(body);
        let tag = notice::tag(&kind, &Value::Null);
        let row = insert_notice(conn, &id, agent_id, &message, Some(&tag)).await?;
        stored.push((message, row));
    }
    sqlx::query("DELETE FROM pending_notices WHERE agent_id = ?")
        .bind(agent_id)
        .execute(conn)
        .await?;
    Ok(stored)
}

/// The value the newest visible notice of `kind` stated, inherited rows
/// included. `None` when there is no such row.
pub async fn latest_notice(
    pool: &SqlitePool,
    agent_id: &str,
    kind: NoticeKind,
) -> Result<Option<Value>, sqlx::Error> {
    let tag: Option<String> = sqlx::query_scalar(
        "SELECT h.notice FROM agents a JOIN agent_history h
           ON h.agent_id = a.id OR (h.agent_id = a.ephemeral_parent_id
             AND h.seq <= a.ephemeral_history_snapshot_rowid)
         WHERE a.id = ? AND h.notice IS NOT NULL AND json_extract(h.notice, '$.kind') = ?
         ORDER BY h.agent_id = a.id DESC, h.seq DESC LIMIT 1",
    )
    .bind(agent_id)
    .bind(kind.as_str())
    .fetch_optional(pool)
    .await?;
    tag.map(|tag| {
        let mut tag: Value =
            serde_json::from_str(&tag).map_err(|error| sqlx::Error::Decode(error.into()))?;
        Ok(tag["value"].take())
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, AgentStatus};
    use crate::history_projection::HistoryOrigin;
    use crate::prefix::Notice;
    use crate::test_support;
    use serde_json::json;

    async fn texts(pool: &SqlitePool, id: &str) -> Vec<String> {
        let rows = db::get_history_messages(pool, id).await.unwrap();
        let text = |row: &ChatMessage| row.content.first_text().unwrap().to_owned();
        rows.iter().map(text).collect()
    }

    #[tokio::test]
    async fn notices_wait_while_a_turn_runs_and_land_in_order_once() {
        use AgentStatus::{Executing, Idle, Reconnecting};
        use NoticeKind::{Identity, Pin, Scout, Skill, Workstream};
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let post = |kind, body: &'static str| {
            let posted = post_notice(&pool, &id, kind, body);
            async move { posted.await.unwrap() }
        };
        let turn = |from, to| {
            let changed = db::transition_agent_status(&pool, &id, from, to);
            async move { assert!(changed.await.unwrap()) }
        };
        let idle = post(Pin, "idle").await;
        let [(message, row)] = &idle[..] else {
            panic!("{idle:?}")
        };
        assert_eq!(message.role, genai::chat::ChatRole::System);
        assert_eq!(row.origin, HistoryOrigin::Runtime);

        turn(Idle, Executing).await;
        assert!(post(Skill, "first").await.is_empty());
        turn(Executing, Reconnecting).await;
        assert!(post(Scout, "second").await.is_empty());
        let early = append_queued_notices_if_idle(&pool, &id).await.unwrap();
        assert!(early.is_empty(), "a running turn keeps its own queue");
        assert_eq!(texts(&pool, &id).await, ["idle"]);
        let other = test_support::agent(&pool, "b").await.id;
        assert!(append_queued_notices(&pool, &other)
            .await
            .unwrap()
            .is_empty());

        let stored = append_queued_notices(&pool, &id).await.unwrap();
        let seqs: Vec<_> = stored.iter().map(|(_, row)| row.seq).collect();
        assert!(seqs.is_sorted() && seqs[0] > row.seq, "{seqs:?}");
        assert_eq!(texts(&pool, &id).await, ["idle", "first", "second"]);
        assert!(append_queued_notices(&pool, &id).await.unwrap().is_empty());

        // Left over from the turn: an idle post must not overtake it.
        assert!(post(Identity, "now B").await.is_empty());
        turn(Reconnecting, Idle).await;
        let both = post(Identity, "now C").await;
        assert_eq!(both.len(), 2, "the caller emits the older row too");
        assert_eq!(texts(&pool, &id).await[3..], ["now B", "now C"]);

        turn(Idle, Executing).await;
        assert!(post(Workstream, "late").await.is_empty());
        turn(Executing, Idle).await;
        let late = append_queued_notices_if_idle(&pool, &id).await.unwrap();
        assert_eq!(late.len(), 1);
        let tags: Vec<String> =
            sqlx::query_scalar("SELECT notice FROM agent_history WHERE agent_id = ? ORDER BY seq")
                .bind(&id)
                .fetch_all(&pool)
                .await
                .unwrap();
        let kinds = [
            "pin",
            "skill",
            "scout",
            "identity",
            "identity",
            "workstream",
        ];
        assert_eq!(
            tags,
            kinds.map(|kind| format!(r#"{{"kind":"{kind}","value":null}}"#))
        );
        assert!(post_notice(&pool, "missing", Pin, "x").await.is_err());
    }

    #[tokio::test]
    async fn the_newest_visible_fact_wins_and_survives_a_compaction_tail() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let kind = NoticeKind::Github;
        let state = |agent: &str, value: Value| {
            let notice = Some(Notice { kind, value });
            let (pool, agent) = (pool.clone(), agent.to_owned());
            async move {
                let meta = db::RowMeta {
                    notice,
                    from_label: Some("system"),
                    ..Default::default()
                };
                let message = ChatMessage::system("fact");
                let row = db::append_history_row(&pool, &agent, &message, &[], meta).await;
                row.unwrap().seq
            }
        };
        let last = |agent: &str| {
            let (pool, agent) = (pool.clone(), agent.to_owned());
            async move { latest_notice(&pool, &agent, kind).await.unwrap() }
        };
        assert_eq!(last(&id).await, None);
        state(&id, json!(["a/a"])).await;
        let snapshot = state(&id, json!(["a/b"])).await;
        let fork = db::create_ephemeral_agent(
            &pool,
            "f",
            None,
            None,
            None,
            None,
            None,
            None,
            &id,
            Some(snapshot),
        );
        let fork = fork.await.unwrap().id;
        state(&id, json!(["a/c"])).await;
        post_notice(&pool, &id, NoticeKind::Pin, "event")
            .await
            .unwrap();
        assert_eq!(last(&id).await, Some(json!(["a/c"])));
        assert_eq!(
            last(&fork).await,
            Some(json!(["a/b"])),
            "bounded by the fork"
        );
        state(&fork, Value::Null).await;
        assert_eq!(last(&fork).await, Some(Value::Null));

        let summary = ChatMessage::user("summary");
        db::replace_history_prefix_with_summary(&pool, &id, &summary, snapshot + 1)
            .await
            .unwrap();
        assert_eq!(last(&id).await, Some(json!(["a/c"])));
        db::replace_history_with_summary(&pool, &id, &summary)
            .await
            .unwrap();
        assert_eq!(
            last(&id).await,
            None,
            "a summarized fact is no longer stated"
        );
    }
}
