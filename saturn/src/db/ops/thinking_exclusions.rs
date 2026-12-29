use sqlx::{types::Json, SqliteConnection, SqliteExecutor, SqlitePool};
use std::collections::BTreeSet;

pub async fn thinking_exclusions(
    pool: &SqlitePool,
    agent_id: &str,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let rows = sqlx::query_scalar("SELECT digest FROM thinking_exclusions WHERE agent_id = ?")
        .bind(agent_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Excludes `digests` for good. Returns how many were not yet; the next
/// request then differs from the last one.
pub async fn record_thinking_drops(
    pool: &SqlitePool,
    agent_id: &str,
    digests: &BTreeSet<String>,
) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let new = record(&mut *tx, agent_id, digests).await?;
    if new > 0 {
        super::prefix::clear_sent_on(&mut tx, agent_id).await?;
    }
    tx.commit().await?;
    Ok(new)
}

/// Whether every reasoning item in `ids` was stored before `epoch` began.
/// Within the same second nobody can tell, so there it was not.
pub async fn is_older_than_epoch(
    pool: &SqlitePool,
    epoch: i64,
    ids: &[String],
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM agent_prefix p
           JOIN agent_history h ON h.agent_id = p.agent_id AND h.created_at >= p.created_at
           JOIN json_each(?) id ON instr(h.message_json, '\"' || id.value || '\"')
         WHERE p.epoch = ?)",
    )
    .bind(Json(ids))
    .bind(epoch)
    .fetch_one(pool)
    .await
}

/// Binds to `binding` the reasoning that `agent_id` reads, a fork's parent rows
/// included, if it came by `protocol` before replies named their destination.
pub async fn adopt_reasoning(
    pool: &SqlitePool,
    agent_id: &str,
    protocol: &serde_json::Value,
    binding: &str,
) -> Result<(), sqlx::Error> {
    // Unlike a parse in Rust, `json_set` keeps every other byte of a row.
    sqlx::query(
        "UPDATE agent_history SET message_json = json_set(message_json, old.marker || '.binding', ?1)
         FROM (SELECT h.seq AS row, part.fullkey || '.Custom.data' AS marker
           FROM agents a JOIN agent_history h ON h.agent_id IN (a.id, a.ephemeral_parent_id)
           JOIN json_each(CASE WHEN instr(h.message_json, ?2) AND json_valid(h.message_json)
             THEN h.message_json END, '$.content') part
           WHERE a.id = ?3 AND (h.agent_id = a.id OR h.seq <= a.ephemeral_history_snapshot_rowid)
             AND json_extract(h.message_json, marker || '.type') = ?2
             AND json_type(h.message_json, marker || '.binding') IS NULL
             AND json_extract(h.message_json, marker || '.protocol.provider') IS ?4
             AND json_extract(h.message_json, marker || '.protocol.adapter') IS ?5) old
         WHERE seq = old.row",
    )
    .bind(binding)
    .bind(crate::reasoning::PROVENANCE)
    .bind(agent_id)
    .bind(protocol["provider"].as_str())
    .bind(protocol["adapter"].as_str())
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn record<'e>(
    executor: impl SqliteExecutor<'e>,
    agent_id: &str,
    digests: &BTreeSet<String>,
) -> Result<usize, sqlx::Error> {
    if digests.is_empty() {
        return Ok(0);
    }
    let inserted = sqlx::query(
        "INSERT INTO thinking_exclusions (agent_id, digest)
         SELECT ?, value FROM json_each(?) WHERE true
         ON CONFLICT(agent_id, digest) DO NOTHING",
    )
    .bind(agent_id)
    .bind(Json(digests))
    .execute(executor)
    .await?;
    Ok(inserted.rows_affected() as usize)
}

// Global seq order distinguishes pre-summary fork turns even at promotion.
pub(super) async fn before_summary(
    conn: &mut SqliteConnection,
    fork: &str,
    summary_seq: i64,
) -> Result<BTreeSet<String>, sqlx::Error> {
    use futures::TryStreamExt;
    let mut messages = sqlx::query_scalar::<_, String>(
        "SELECT message_json FROM agent_history WHERE agent_id = ? AND seq < ?",
    )
    .bind(fork)
    .bind(summary_seq)
    .fetch(conn);
    let mut excluded = BTreeSet::new();
    while let Some(json) = messages.try_next().await? {
        // Corrupt fork rows are not replayed and must not block the parent.
        if let Ok(message) = serde_json::from_str(&json) {
            excluded.extend(crate::reasoning::native_thinking_digests(&message));
        }
    }
    Ok(excluded)
}

pub(super) async fn inherit(
    conn: &mut SqliteConnection,
    source: &str,
    child: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO thinking_exclusions (agent_id, digest)
         SELECT ?, digest FROM thinking_exclusions WHERE agent_id = ?
         ON CONFLICT(agent_id, digest) DO NOTHING",
    )
    .bind(child)
    .bind(source)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, test_support};
    use genai::chat::ChatMessage;
    use serde_json::{json, Value};

    async fn say(pool: &SqlitePool, id: &str) -> i64 {
        db::append_history_message(
            pool,
            id,
            &ChatMessage::assistant("answer"),
            None,
            Some("self"),
        )
        .await
        .unwrap()
        .seq
    }

    async fn drops(pool: &SqlitePool, id: &str, ids: &[&str]) -> usize {
        let digests = ids.iter().map(|d| d.to_string()).collect();
        record_thinking_drops(pool, id, &digests).await.unwrap()
    }

    #[tokio::test]
    async fn exclusions_and_distinct_drop_counts_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::DatabaseConfig {
            path: dir.path().join("canvas.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = db::create_pool(&cfg).await.unwrap();
        db::run_migrations(&pool).await.unwrap();
        let id = test_support::agent(&pool, "parent").await.id;
        assert!(thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        let (left, right) = tokio::join!(
            drops(&pool, &id, &["a", "b"]),
            drops(&pool, &id, &["b", "c"])
        );
        assert_eq!(left + right, 3);
        pool.close().await;
        let pool = db::create_pool(&cfg).await.unwrap();
        assert!(!thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        assert_eq!(drops(&pool, &id, &["a", "b", "c", "d"]).await, 1);
        sqlx::query("DELETE FROM agents WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(thinking_exclusions(&pool, &id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn inherited_history_copies_exclusions_by_value_but_public_asks_start_strict() {
        let pool = test_support::pool().await;
        let parent = test_support::agent(&pool, "parent").await;
        let seq = say(&pool, &parent.id).await;
        assert_eq!(drops(&pool, &parent.id, &["a"]).await, 1);
        let fork = db::create_ephemeral_agent(
            &pool,
            "fork",
            None,
            None,
            None,
            None,
            None,
            None,
            &parent.id,
            Some(seq),
        )
        .await
        .unwrap();
        let branch = db::duplicate_persistent_agent(
            &pool,
            &Default::default(),
            &parent,
            "branch",
            Some(seq),
        )
        .await
        .unwrap();
        let ask = db::create_initial_ask(
            &pool,
            &parent,
            &db::MessageSender::User("system".into()),
            "why?",
            &[],
            0,
            None,
        )
        .await
        .unwrap();
        assert!(thinking_exclusions(&pool, &ask.fork.id)
            .await
            .unwrap()
            .is_empty());
        assert!(!thinking_exclusions(&pool, &fork.id)
            .await
            .unwrap()
            .is_empty());
        assert!(!thinking_exclusions(&pool, &branch.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(drops(&pool, &fork.id, &["a", "b"]).await, 1);
        let promoted =
            db::materialize_persistent_fork(&pool, &Default::default(), &fork, "promoted")
                .await
                .unwrap();
        assert!(!thinking_exclusions(&pool, &promoted.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(drops(&pool, &promoted.id, &["a", "b", "c"]).await, 1);
        assert_eq!(drops(&pool, &branch.id, &["a", "b", "c"]).await, 2);
        assert_eq!(drops(&pool, &parent.id, &["a", "b", "c"]).await, 2);
    }

    async fn epoch(pool: &SqlitePool, id: &str) -> i64 {
        use crate::prefix::{ensure, Baked, Rendered, ToolSet};
        let render = |_| async {
            let tools = ToolSet::new(Vec::new(), Default::default(), Default::default());
            Ok::<_, crate::executor::ExecutorError>(Rendered {
                system: "prompt".into(),
                tools: tools.unwrap(),
                baked: Baked::new(),
            })
        };
        ensure(pool, id, render).await.unwrap().epoch
    }

    #[tokio::test]
    async fn an_item_is_older_than_an_epoch_that_began_after_it() {
        let pool = &test_support::pool().await;
        let id = test_support::agent(pool, "removed").await.id;
        for item in ["rs_1", "rs_12"] {
            let item = json!({"type":"reasoning", "id":item});
            let item = genai::chat::ContentPart::from_custom(item, None);
            let row = ChatMessage::assistant(vec![item]);
            db::append_history_message(pool, &id, &row, None, Some("self"))
                .await
                .unwrap();
        }
        let age = "UPDATE agent_history SET created_at = created_at - 60
                   WHERE instr(message_json, '\"rs_1\"')";
        sqlx::query(age).execute(pool).await.unwrap();
        let epoch = epoch(pool, &id).await;
        let same_second = "UPDATE agent_prefix SET created_at =
                           (SELECT MAX(created_at) FROM agent_history)";
        sqlx::query(same_second).execute(pool).await.unwrap();
        for (items, older) in [
            (&["rs_1"][..], true),
            (&["rs_12"], false),
            (&["rs_1", "rs_12"], false),
        ] {
            let items: Vec<_> = items.iter().map(|id| id.to_string()).collect();
            let is_older = is_older_than_epoch(pool, epoch, &items).await;
            assert_eq!(is_older.unwrap(), older, "{items:?}");
        }
    }

    #[tokio::test]
    async fn old_reasoning_is_adopted_in_the_rows_that_an_agent_reads() {
        use crate::{provider_keys::ProviderName, reasoning::PROVENANCE};
        let pool = &test_support::pool().await;
        let protocol = |model| crate::reasoning::protocol(Some(ProviderName::OpenAI), model);
        let (own, other) = (protocol("openai_resp::gpt-5.6"), protocol("gpt-4o"));
        // No Rust parse keeps this float; the labels are not of the message.
        let row = |protocol: &Value, binding: Option<Value>| {
            let mut marker = json!({"type":PROVENANCE, "protocol":protocol});
            if let Some(binding) = binding {
                marker["binding"] = binding;
            }
            let call = json!({"fn_arguments":{"text":"\u{1}\u{e9}", "ratio":"RATIO"}});
            let content = json!([{"ToolCall":call}, {"Custom":{"data":marker}}]);
            let row = json!({"role":"Assistant", "content":content, "labels":{"a":"b"}});
            row.to_string()
                .replace("\"RATIO\"", "0.30000000000000000999")
        };
        let put = async |id: &str, json: &str| {
            let seq = say(pool, id).await;
            let sql = "UPDATE agent_history SET message_json = ? WHERE seq = ?";
            let put = sqlx::query(sql).bind(json).bind(seq).execute(pool);
            put.await.unwrap();
            seq
        };
        let rows = async |id: &str| -> Vec<String> {
            let sql = "SELECT message_json FROM agent_history WHERE agent_id = ? ORDER BY seq";
            let rows = sqlx::query_scalar(sql).bind(id).fetch_all(pool);
            rows.await.unwrap()
        };
        let old = row(&own, None);
        let bound = |to: &str| row(&own, Some(json!(to)));

        let parent = test_support::agent(pool, "parent").await.id;
        let stranger = test_support::agent(pool, "stranger").await.id;
        let seen = Some(put(&parent, &old).await);
        let fork = db::create_ephemeral_agent(
            pool, "fork", None, None, None, None, None, None, &parent, seen,
        );
        let fork = fork.await.unwrap().id;
        put(&parent, &old).await;
        put(&stranger, &old).await;
        let kept = [
            row(&other, None),
            row(&own, Some(Value::Null)),
            bound("elsewhere"),
            format!("{{broken {PROVENANCE}"),
            json!({"role":"User", "content":PROVENANCE}).to_string(),
        ];
        for json in kept.iter().chain([&old]) {
            put(&fork, json).await;
        }

        adopt_reasoning(pool, &fork, &own, "here").await.unwrap();
        assert_eq!(rows(&fork).await, [&kept[..], &[bound("here")]].concat());
        assert_eq!(rows(&parent).await, [bound("here"), old.clone()]);
        adopt_reasoning(pool, &parent, &own, "there").await.unwrap();
        assert_eq!(rows(&parent).await, [bound("here"), bound("there")]);
        assert_eq!(rows(&stranger).await, [old]);
    }

    fn signed(signature: &str) -> ChatMessage {
        use crate::provider_keys::ProviderName;
        use genai::adapter::AdapterKind;
        use genai::chat::{ContentPart, MessageContent, StreamEnd};
        crate::reasoning::captured_message(
            StreamEnd {
                captured_content: Some(MessageContent::from_parts(vec![
                    ContentPart::ReasoningContent("thought".into()),
                    ContentPart::ThoughtSignature(signature.into()),
                    ContentPart::Text("answer".into()),
                ])),
                ..Default::default()
            },
            Some(ProviderName::Anthropic),
            AdapterKind::Anthropic,
        )
    }

    #[tokio::test]
    async fn summary_and_exclusions_commit_together_with_remapped_fork_bounds() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "parent").await.id;
        let append = |message| db::append_history_message(&pool, &id, message, None, Some("self"));
        let summarized = signed("summarized");
        let first = signed("retained");
        let last = signed("after-fork");
        append(&summarized).await.unwrap();
        let seq = append(&first).await.unwrap().seq;
        let fork = db::create_ephemeral_agent(
            &pool,
            "fork",
            None,
            None,
            None,
            None,
            None,
            None,
            &id,
            Some(seq),
        )
        .await
        .unwrap();
        append(&last).await.unwrap();
        let summary = ChatMessage::system("summary");
        let compact = || db::replace_history_prefix_with_summary(&pool, &id, &summary, seq);
        sqlx::query("CREATE TRIGGER fail_exclusion BEFORE INSERT ON thinking_exclusions
            WHEN EXISTS (SELECT 1 FROM agents WHERE id = NEW.agent_id AND ephemeral_parent_id IS NOT NULL)
            BEGIN SELECT RAISE(ABORT, 'fixture'); END")
            .execute(&pool).await.unwrap();
        assert!(compact().await.is_err());
        assert!(thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        assert_eq!(
            db::get_own_history_rowids(&pool, &id).await.unwrap()[1],
            seq
        );
        sqlx::query("DROP TRIGGER fail_exclusion")
            .execute(&pool)
            .await
            .unwrap();
        compact().await.unwrap();
        let mut expected = crate::reasoning::native_thinking_digests(&first);
        assert_eq!(expected.len(), 1);
        assert_eq!(
            thinking_exclusions(&pool, &fork.id).await.unwrap(),
            expected
        );
        expected.extend(crate::reasoning::native_thinking_digests(&last));
        assert_eq!(expected.len(), 2);
        assert_eq!(thinking_exclusions(&pool, &id).await.unwrap(), expected);
        let messages = db::get_history_messages(&pool, &id).await.unwrap();
        assert_eq!(
            serde_json::to_value(messages).unwrap(),
            json!([summary, first, last])
        );
    }

    #[tokio::test]
    async fn parent_summary_invalidates_fork_turns_before_and_after_promotion() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "parent").await.id;
        let answer = signed("fork-only");
        let expected = crate::reasoning::native_thinking_digests(&answer);
        for terminated in [false, true] {
            let bound = say(&pool, &id).await;
            let fork = db::create_ephemeral_agent(
                &pool,
                "fork",
                None,
                None,
                None,
                None,
                None,
                None,
                &id,
                Some(bound),
            )
            .await
            .unwrap();
            db::append_history_message(&pool, &fork.id, &answer, None, Some("self"))
                .await
                .unwrap();
            if terminated {
                db::force_terminate_agent(&pool, &fork.id).await.unwrap();
            }
            db::replace_history_with_summary(&pool, &id, &ChatMessage::system("summary"))
                .await
                .unwrap();
            let fork = db::get_agent(&pool, &fork.id).await.unwrap().unwrap();
            if !terminated {
                assert_eq!(
                    thinking_exclusions(&pool, &fork.id).await.unwrap(),
                    expected
                );
            }
            let promoted = db::materialize_persistent_fork(
                &pool,
                &Default::default(),
                &fork,
                &format!("continued-{terminated}"),
            )
            .await
            .unwrap();
            assert_eq!(
                thinking_exclusions(&pool, &promoted.id).await.unwrap(),
                expected
            );
            assert!(thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn only_clean_rewinds_and_compactions_reset_exclusions() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "parent").await.id;
        say(&pool, &id).await;
        let seq = say(&pool, &id).await;
        let summary = ChatMessage::system("summary");
        assert_eq!(drops(&pool, &id, &["a"]).await, 1);
        db::replace_history_prefix_with_summary(&pool, &id, &summary, seq)
            .await
            .unwrap();
        assert!(!thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        let rows = db::get_own_history_rowids(&pool, &id).await.unwrap();
        for (seq, enabled) in [(rows[1], true), (rows[0], false)] {
            let anchor = db::get_history_row_id_by_seq(&pool, &id, seq)
                .await
                .unwrap()
                .unwrap();
            db::revert_history_from_row_id(&pool, &Default::default(), &id, &anchor)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                !thinking_exclusions(&pool, &id).await.unwrap().is_empty(),
                enabled
            );
        }
        say(&pool, &id).await;
        let snapshot = db::get_history_snapshot(&pool, &id).await.unwrap().unwrap();
        say(&pool, &id).await;
        assert_eq!(drops(&pool, &id, &["b"]).await, 1);
        db::commit_history_compaction(
            &pool,
            &snapshot.revision,
            &summary,
            db::HistoryCompactionMode::WholeReplace,
        )
        .await
        .unwrap();
        assert!(!thinking_exclusions(&pool, &id).await.unwrap().is_empty());
        db::replace_history_with_summary(&pool, &id, &summary)
            .await
            .unwrap();

        assert!(thinking_exclusions(&pool, &id).await.unwrap().is_empty());
    }
}
