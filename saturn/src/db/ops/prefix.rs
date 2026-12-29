//! Stored request prefixes: one epoch per agent over content-addressed bodies.
use super::history::survey_history;
use super::{now, thinking_exclusions};
use crate::prefix::{Baked, BindingMode, Sent};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use sqlx::{SqliteConnection, SqlitePool};

/// The user's instruction text a prefix is rendered from.
#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct Instructions {
    /// The canvas-wide addendum.
    pub global: String,
    /// The agent's own `system_prompt`.
    pub agent: String,
}

impl Instructions {
    pub fn digest(&self) -> String {
        let text = Sha256::new()
            .chain_update(&self.global)
            .chain_update([0])
            .chain_update(&self.agent);
        hex::encode(text.finalize())
    }
}

/// An agent's current epoch with its bodies.
#[derive(Debug, sqlx::FromRow)]
pub struct PrefixRow {
    pub epoch: i64,
    pub reason: String,
    pub system: String,
    pub tools_digest: String,
    pub tools: String,
    pub instructions_digest: String,
    pub baked: Json<Baked>,
    pub binding: String,
    pub sent_adapter: Option<String>,
    pub sent_len: Option<i64>,
    pub sent_chain: Option<String>,
}

/// A rendered prefix to store as the next epoch.
pub struct NewPrefix<'a> {
    pub instructions: &'a Instructions,
    pub system: &'a str,
    pub tools: &'a str,
    pub baked: &'a Baked,
    /// Store it only while no turn of the agent runs.
    pub idle: bool,
}

/// Instructions that bind `agent_id`: its parent's while it runs on inherited
/// history, since both share one prefix, else its own.
pub async fn prefix_instructions<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    agent_id: &str,
) -> Result<Instructions, sqlx::Error> {
    sqlx::query_as(
        "SELECT
           COALESCE((SELECT value FROM settings WHERE key = 'system_prompt_addendum'), '') AS global,
           COALESCE((SELECT o.system_prompt FROM agents o WHERE o.id = CASE
             WHEN a.ephemeral_history_snapshot_rowid IS NULL THEN a.id
             ELSE a.ephemeral_parent_id END), '') AS agent
         FROM agents a WHERE a.id = ?",
    )
    .bind(agent_id)
    .fetch_one(executor)
    .await
}

pub async fn get_prefix(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<Option<PrefixRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.*, s.body AS system, t.body AS tools FROM agent_prefix p
         JOIN prefix_blobs s ON s.digest = p.system_digest
         JOIN prefix_blobs t ON t.digest = p.tools_digest
         WHERE p.agent_id = ?",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await
}

/// Whether the agent has a stored prefix, readable or not.
pub(crate) async fn has_prefix<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    agent_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_prefix WHERE agent_id = ?)")
        .bind(agent_id)
        .fetch_one(executor)
        .await
}

/// Whether an epoch was stored, else what kept it from being that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Committed {
    Stored,
    /// The epoch is no longer the one seen, or the instructions changed after
    /// the new one was rendered: read again.
    Stale,
    /// A turn of the agent runs, against [`NewPrefix::idle`].
    Busy,
}

/// Stores the next epoch and excludes all thinking in the history it will
/// precede, if the current epoch is still `seen`.
pub async fn commit_prefix(
    pool: &SqlitePool,
    agent_id: &str,
    seen: Option<i64>,
    new: NewPrefix<'_>,
) -> Result<Committed, sqlx::Error> {
    // Outside the write lock: newer thinking implies an epoch not `seen`.
    let history = survey_history(&mut *pool.acquire().await?, agent_id).await?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: Option<(i64, String)> =
        sqlx::query_as("SELECT epoch, instructions_digest FROM agent_prefix WHERE agent_id = ?")
            .bind(agent_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current.as_ref().map(|(epoch, _)| *epoch) != seen
        || prefix_instructions(&mut *tx, agent_id).await? != *new.instructions
    {
        return Ok(Committed::Stale);
    }
    if new.idle {
        let idle: bool = sqlx::query_scalar("SELECT status = 'idle' FROM agents WHERE id = ?")
            .bind(agent_id)
            .fetch_one(&mut *tx)
            .await?;
        if !idle {
            return Ok(Committed::Busy);
        }
    }
    let instructions = new.instructions.digest();
    let reason = match current {
        Some((_, stored)) if stored != instructions => "instructions",
        None if history.rows == 0 => "new",
        None if history.compacted => "compaction",
        _ => "adopted",
    };
    thinking_exclusions::record(&mut *tx, agent_id, &history.thinking).await?;
    let mut digests = Vec::with_capacity(2);
    for body in [new.system, new.tools] {
        let digest = hex::encode(Sha256::digest(body));
        sqlx::query("INSERT INTO prefix_blobs (digest, body) VALUES (?, ?) ON CONFLICT DO NOTHING")
            .bind(&digest)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        digests.push(digest);
    }
    delete_prefix_on(&mut tx, agent_id).await?;
    sqlx::query(
        "INSERT INTO agent_prefix (agent_id, reason, system_digest, tools_digest,
           instructions_digest, baked, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(agent_id)
    .bind(reason)
    .bind(&digests[0])
    .bind(&digests[1])
    .bind(&instructions)
    .bind(Json(new.baked))
    .bind(now())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM prefix_blobs WHERE digest NOT IN
         (SELECT system_digest FROM agent_prefix UNION SELECT tools_digest FROM agent_prefix)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Committed::Stored)
}

/// Makes the agent's next request start a new epoch.
pub(super) async fn delete_prefix_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM agent_prefix WHERE agent_id = ?")
        .bind(agent_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Gives `to` the bodies, facts, binding and thinking exclusions of `from`'s
/// epoch under a new number, in the caller's transaction. `false` when `from`
/// has none or `to` already has its own.
pub(crate) async fn copy_prefix_on(
    conn: &mut SqliteConnection,
    from: &str,
    to: &str,
) -> Result<bool, sqlx::Error> {
    let copied = sqlx::query(
        "INSERT INTO agent_prefix (agent_id, reason, system_digest, tools_digest,
           instructions_digest, baked, binding, created_at)
         SELECT ?, 'inherited', system_digest, tools_digest, instructions_digest, baked, binding, ?
         FROM agent_prefix WHERE agent_id = ? ON CONFLICT(agent_id) DO NOTHING",
    )
    .bind(to)
    .bind(now())
    .bind(from)
    .execute(&mut *conn)
    .await?;
    if copied.rows_affected() == 0 {
        return Ok(false);
    }
    thinking_exclusions::inherit(conn, from, to).await?;
    Ok(true)
}

/// Remembers `mode` until the epoch ends; ignored once `epoch` is replaced.
pub async fn set_prefix_binding(
    pool: &SqlitePool,
    epoch: i64,
    mode: BindingMode,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE agent_prefix SET binding = ? WHERE epoch = ?")
        .bind(mode.as_str())
        .bind(epoch)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remembers what `epoch` last sent; ignored once `epoch` is replaced.
pub async fn record_sent_prefix(
    pool: &SqlitePool,
    epoch: i64,
    sent: &Sent,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE agent_prefix SET sent_adapter = ?, sent_len = ?, sent_chain = ? WHERE epoch = ?",
    )
    .bind(&sent.adapter)
    .bind(sent.len)
    .bind(&sent.chain)
    .bind(epoch)
    .execute(pool)
    .await?;
    Ok(())
}

/// A shorter history no longer extends what was sent; the epoch stays.
pub(super) async fn clear_sent_on(
    conn: &mut SqliteConnection,
    agent_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE agent_prefix SET sent_adapter = NULL, sent_len = NULL, sent_chain = NULL
         WHERE agent_id = ?",
    )
    .bind(agent_id)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Committed::{Stale, Stored};
    use super::*;
    use crate::{db, test_support};
    use genai::chat::ChatMessage;

    async fn commit(pool: &SqlitePool, id: &str, seen: Option<i64>, system: &str) -> Committed {
        let instructions = prefix_instructions(pool, id).await.unwrap();
        let new = NewPrefix {
            instructions: &instructions,
            system,
            tools: "tools",
            baked: &Baked::new(),
            idle: false,
        };
        commit_prefix(pool, id, seen, new).await.unwrap()
    }

    async fn row(pool: &SqlitePool, id: &str) -> PrefixRow {
        get_prefix(pool, id).await.unwrap().unwrap()
    }

    async fn say(pool: &SqlitePool, id: &str, message: &ChatMessage) -> i64 {
        let row = db::append_history_message(pool, id, message, None, Some("self")).await;
        row.unwrap().seq
    }

    fn signed() -> ChatMessage {
        use crate::provider_keys::ProviderName;
        use genai::adapter::AdapterKind;
        use genai::chat::{ContentPart, MessageContent, StreamEnd};
        let content = MessageContent::from_parts(vec![
            ContentPart::ReasoningContent("thought".into()),
            ContentPart::ThoughtSignature("signature".into()),
            ContentPart::Text("answer".into()),
        ]);
        let end = StreamEnd {
            captured_content: Some(content),
            ..Default::default()
        };
        let provider = Some(ProviderName::Anthropic);
        crate::reasoning::captured_message(end, provider, AdapterKind::Anthropic)
    }

    #[tokio::test]
    async fn a_commit_replaces_only_the_epoch_it_saw_and_names_its_reason() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        assert_eq!(commit(&pool, &id, None, "one").await, Stored);
        let first = row(&pool, &id).await;
        assert_eq!((&*first.reason, &*first.system), ("new", "one"));
        assert_eq!(commit(&pool, &id, None, "late").await, Stale);
        let other = Some(first.epoch + 1);
        assert_eq!(commit(&pool, &id, other, "late").await, Stale);
        assert_eq!(row(&pool, &id).await.epoch, first.epoch);

        let seen = Some(first.epoch);
        assert_eq!(commit(&pool, &id, seen, "two").await, Stored);
        let second = row(&pool, &id).await;
        assert_eq!((&*second.reason, &*second.system), ("adopted", "two"));
        let stale = prefix_instructions(&pool, &id).await.unwrap();
        db::set_setting(&pool, "system_prompt_addendum", "edited")
            .await
            .unwrap();
        let new = NewPrefix {
            instructions: &stale,
            system: "stale",
            tools: "tools",
            baked: &Baked::new(),
            idle: false,
        };
        let seen = Some(second.epoch);
        let late = commit_prefix(&pool, &id, seen, new).await.unwrap();
        assert_eq!(late, Stale);
        assert_eq!(commit(&pool, &id, seen, "three").await, Stored);
        assert_eq!(row(&pool, &id).await.reason, "instructions");

        let bodies: Vec<String> = sqlx::query_scalar("SELECT body FROM prefix_blobs ORDER BY body")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(bodies, ["three", "tools"], "replaced bodies are dropped");
    }

    #[tokio::test]
    async fn adopting_a_conversation_excludes_the_thinking_it_already_holds() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let snapshot = say(&pool, &id, &signed()).await;
        let expected = crate::reasoning::native_thinking_digests(&signed());
        assert!(!expected.is_empty());
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, created_at)
             VALUES ('corrupt', ?, '{', 0)",
        )
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
        let fork = |title: &'static str| {
            let created = db::create_ephemeral_agent(
                &pool,
                title,
                None,
                None,
                None,
                None,
                None,
                None,
                &id,
                Some(snapshot),
            );
            async move { created.await.unwrap().id }
        };
        let (own, shared) = (fork("own").await, fork("shared").await);
        for agent in [&id, &own] {
            assert_eq!(commit(&pool, agent, None, "prompt").await, Stored);
            assert_eq!(row(&pool, agent).await.reason, "adopted");
            let excluded = db::thinking_exclusions(&pool, agent).await.unwrap();
            assert_eq!(excluded, expected);
        }
        // The parent's epoch began after this fork was created.
        assert!(crate::prefix::for_fork(&pool, &id, &shared).await.unwrap());
        let excluded = db::thinking_exclusions(&pool, &shared).await.unwrap();
        assert_eq!(excluded, expected);
    }

    #[tokio::test]
    async fn compaction_drops_the_epoch_in_its_commit_and_revert_keeps_it() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let summary = ChatMessage::user("summary");
        say(&pool, &id, &summary).await;
        let last = say(&pool, &id, &summary).await;
        assert_eq!(commit(&pool, &id, None, "prompt").await, Stored);
        let epoch = row(&pool, &id).await.epoch;
        let sent = Sent {
            adapter: "Anthropic".into(),
            len: 3,
            chain: "chain".into(),
        };
        record_sent_prefix(&pool, epoch, &sent).await.unwrap();
        set_prefix_binding(&pool, epoch, BindingMode::DropBlock)
            .await
            .unwrap();
        let stored = row(&pool, &id).await;
        assert_eq!((stored.sent_len, &*stored.binding), (Some(3), "drop_block"));

        let anchor = db::get_history_row_id_by_seq(&pool, &id, last)
            .await
            .unwrap();
        db::revert_history_from_row_id(&pool, &Default::default(), &id, &anchor.unwrap())
            .await
            .unwrap();
        let reverted = row(&pool, &id).await;
        assert_eq!((reverted.epoch, &*reverted.binding), (epoch, "drop_block"));
        assert_eq!((reverted.sent_len, reverted.sent_chain), (None, None));

        let refused = std::collections::BTreeSet::from(["thought".to_string()]);
        for sent_len in [None, Some(3)] {
            record_sent_prefix(&pool, epoch, &sent).await.unwrap();
            let new = db::record_thinking_drops(&pool, &id, &refused);
            assert_eq!(new.await.unwrap(), usize::from(sent_len.is_none()));
            assert_eq!(row(&pool, &id).await.sent_len, sent_len);
        }

        sqlx::raw_sql(
            "CREATE TRIGGER fail BEFORE UPDATE ON agents
             BEGIN SELECT RAISE(ABORT, 'fixture'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(db::replace_history_with_summary(&pool, &id, &summary)
            .await
            .is_err());
        assert_eq!(row(&pool, &id).await.epoch, epoch, "rolled back together");
        sqlx::raw_sql("DROP TRIGGER fail")
            .execute(&pool)
            .await
            .unwrap();

        let snapshot = db::get_history_snapshot(&pool, &id).await.unwrap().unwrap();
        let mode = db::HistoryCompactionMode::WholeReplace;
        db::commit_history_compaction(&pool, &snapshot.revision, &summary, mode)
            .await
            .unwrap();
        assert!(get_prefix(&pool, &id).await.unwrap().is_none());
        // Writes for the ended epoch reach nothing, not even its successor.
        assert_eq!(commit(&pool, &id, None, "prompt").await, Stored);
        record_sent_prefix(&pool, epoch, &sent).await.unwrap();
        set_prefix_binding(&pool, epoch, BindingMode::DropBlock)
            .await
            .unwrap();
        let next = row(&pool, &id).await;
        assert_eq!((&*next.reason, &*next.binding), ("compaction", "strict"));
        assert_eq!(next.sent_len, None);
    }

    #[tokio::test]
    async fn instructions_come_from_the_parent_only_for_inherited_history() {
        let pool = test_support::pool().await;
        db::set_setting(&pool, "system_prompt_addendum", "global")
            .await
            .unwrap();
        let mut parent = db::NewAgent::new("parent");
        parent.system_prompt = Some("parent");
        let parent = db::create_agent(&pool, parent).await.unwrap().id;
        for (snapshot, expected) in [(Some(0), "parent"), (None, "own")] {
            let fork = db::create_ephemeral_agent(
                &pool,
                "f",
                None,
                None,
                Some("own"),
                None,
                None,
                None,
                &parent,
                snapshot,
            );
            let fork = fork.await.unwrap().id;
            let read = prefix_instructions(&pool, &fork).await.unwrap();
            assert_eq!((&*read.global, &*read.agent), ("global", expected));
        }
        let split = |global: &str, agent: &str| {
            let (global, agent) = (global.into(), agent.into());
            Instructions { global, agent }.digest()
        };
        assert_ne!(split("ab", "c"), split("a", "bc"));
        assert!(prefix_instructions(&pool, "missing").await.is_err());
    }
}
