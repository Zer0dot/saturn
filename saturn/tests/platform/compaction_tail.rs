//! History persistence and explicit truncation.

use crate::common::{
    connections_in_use, create_test_agent, drain, fork, history_len, scalar, test_pool, wait_until,
    WAIT_DEADLINE,
};
use genai::chat::{ChatMessage, ChatRole};
use saturn::context::{count_history_tokens, force_truncate_to_budget, format_summary_message};
use saturn::db;
use saturn::events::SystemEvent;
use sqlx::SqlitePool;
use tokio::sync::broadcast;

/// Produces ~`approx_tokens` of text (cl100k_base ~1 token/word for ASCII).
fn padding(approx_tokens: usize) -> String {
    "lorem ".repeat(approx_tokens)
}

/// Appends `rows` under `label` (`None`: `user` for user rows, else `self`)
/// and returns the agent's own rowids.
async fn seed(
    pool: &SqlitePool,
    agent_id: &str,
    label: Option<&str>,
    rows: &[ChatMessage],
) -> Vec<i64> {
    for row in rows {
        let by_role = if row.role == ChatRole::User {
            "user"
        } else {
            "self"
        };
        let label = label.unwrap_or(by_role);
        db::append_history_message(pool, agent_id, row, None, Some(label))
            .await
            .unwrap();
    }
    db::get_own_history_rowids(pool, agent_id).await.unwrap()
}

fn users(texts: &[String]) -> Vec<ChatMessage> {
    texts
        .iter()
        .map(|t| ChatMessage::user(t.as_str()))
        .collect()
}

async fn texts(pool: &SqlitePool, agent_id: &str) -> Vec<String> {
    let history = db::get_history_messages(pool, agent_id).await.unwrap();
    history
        .iter()
        .map(|m| m.content.joined_texts().expect("text row"))
        .collect()
}

async fn truncate(pool: &SqlitePool, agent_id: &str, budget: usize) -> usize {
    force_truncate_to_budget(pool, agent_id, budget, &broadcast::channel(8).0)
        .await
        .unwrap()
}

#[tokio::test]
async fn compaction_remaps_live_fork_snapshots() {
    let (u, a) = (ChatMessage::user, ChatMessage::assistant);
    // Seqs are AUTOINCREMENT: an unremapped bound sits below every reinserted
    // row, so the fork would inherit an empty view.
    for (why, label, rows, fork_at, tail_at, summary, want) in [
        (
            "prefix: summary + the tail rows inside the fork's old bound",
            None,
            vec![u("u1"), a("a1"), u("u2"), a("a2"), a("a3")],
            3,
            Some(3),
            "summary of u1/a1/u2",
            vec!["summary of u1/a1/u2", "a2"],
        ),
        (
            "prefix: a pre-tail bound maps to the summary row",
            Some("self"),
            vec![u("u1"), a("a1"), u("u2"), a("a2")],
            1,
            Some(2),
            "S",
            vec!["S"],
        ),
        (
            "whole replace: the bound maps to the summary row",
            Some("self"),
            vec![u("u1"), a("a1")],
            1,
            None,
            "W",
            vec!["W"],
        ),
    ] {
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "parent", None).await;
        let rowids = seed(&pool, &parent.id, label, &rows).await;
        let fork = fork(&pool, "fork", &parent, Some(rowids[fork_at])).await;
        let summary = ChatMessage::assistant(summary);
        match tail_at {
            Some(i) => {
                db::replace_history_prefix_with_summary(&pool, &parent.id, &summary, rowids[i])
                    .await
                    .unwrap()
            }
            None => db::replace_history_with_summary(&pool, &parent.id, &summary)
                .await
                .unwrap(),
        }
        assert_eq!(texts(&pool, &fork.id).await, want, "{why}");
    }
}

#[tokio::test]
async fn whole_replace_drops_the_forks_own_inherited_bound() {
    // The summary covers the inherited rows, so the bound must go: leaving it
    // re-prepends the parent prefix on every load, and a fork whose inherited
    // history alone clears the threshold re-summarizes it every turn forever.
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "parent", None).await;
    let rows = [
        ChatMessage::user("p1"),
        ChatMessage::assistant("p2"),
        ChatMessage::user("p3"),
    ];
    let rowids = seed(&pool, &parent.id, Some("self"), &rows).await;
    let fork = fork(&pool, "fork", &parent, Some(rowids[2])).await;
    seed(&pool, &fork.id, None, &[ChatMessage::assistant("f1")]).await;
    assert_eq!(
        texts(&pool, &fork.id).await,
        ["p1", "p2", "p3", "f1"],
        "fork starts with 3 inherited + 1 own"
    );

    let summary = format_summary_message(999, "everything so far");
    db::replace_history_with_summary(&pool, &fork.id, &summary)
        .await
        .unwrap();

    let after = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(after.len(), 1, "compacted fork keeps only its summary");
    assert_eq!(texts(&pool, &parent.id).await.len(), 3, "parent untouched");
}

#[tokio::test]
async fn force_truncate_drops_the_fewest_oldest_rows_and_pays_for_its_marker() {
    let numbered = |n: usize, tokens: usize| -> Vec<String> {
        (0..n)
            .map(|i| format!("{} row{i}", padding(tokens)))
            .collect()
    };
    let row = padding(1_000);
    let row_cost = saturn::context::count_tokens(&row);
    // The escape hatch behind /retry: summarization already failed, so the only
    // way back is to drop history, visibly, and the smallest bite that works.
    for (why, rows, budget, want_dropped) in [
        (
            "drops oldest until it fits",
            numbered(6, 2_000),
            5_000,
            None,
        ),
        // Survivors flush against the budget: the marker must still fit.
        ("pays for its marker", vec![row; 6], row_cost * 3, None),
        (
            "takes the smallest bite",
            numbered(6, 1_000),
            4_400,
            Some(2),
        ),
        // Keeping one oversized row would bounce between halt and retry.
        (
            "drops one oversized row",
            vec![padding(20_000)],
            5_000,
            Some(1),
        ),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "trunc", None).await;
        seed(&pool, &agent.id, Some("self"), &users(&rows)).await;

        let dropped = truncate(&pool, &agent.id, budget).await;
        assert!(dropped > 0, "{why}: an over-budget history must lose rows");
        if let Some(want) = want_dropped {
            assert_eq!(dropped, want, "{why}");
        }
        let after = db::get_history_messages(&pool, &agent.id).await.unwrap();
        let total = count_history_tokens(&after);
        assert!(total <= budget, "{why}: {total} over {budget}");
        let head = format!("{:?}", after[0]);
        assert!(head.contains("TRUNCATED HISTORY"), "{why}: loss is visible");
        let survivors = &texts(&pool, &agent.id).await[1..];
        assert_eq!(survivors, &rows[dropped..], "{why}: newer rows verbatim");
        let again = truncate(&pool, &agent.id, budget).await;
        assert_eq!(again, 0, "{why}: a fitting history is left alone");
    }
}

#[tokio::test]
async fn force_truncate_announces_the_history_it_invalidated() {
    // Truncation reissues every rowid and seq below the marker; a client that
    // hears nothing keeps rendering rows the DB no longer has.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "announce", None).await;
    seed(
        &pool,
        &agent.id,
        Some("self"),
        &users(&vec![padding(1_000); 4]),
    )
    .await;
    let (tx, mut rx) = broadcast::channel(16);

    force_truncate_to_budget(&pool, &agent.id, 2_000, &tx)
        .await
        .unwrap();

    let names: Vec<_> = drain(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::CompactionStarted { .. } => Some("started"),
            SystemEvent::CompactionCompleted { .. } => Some("completed"),
            _ => None,
        })
        .collect();
    assert_eq!(names, vec!["started", "completed"], "one terminal event");
}

#[tokio::test]
async fn force_truncate_refuses_a_fork_with_a_live_inherited_bound() {
    // Inherited rows aren't this agent's to delete; without the guard the
    // rowid index runs past the end and panics inside the retry handler.
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "tp", None).await;
    let parent_rows: Vec<_> = (0..3).map(|i| format!("{} p{i}", padding(2_000))).collect();
    let rowids = seed(&pool, &parent.id, Some("self"), &users(&parent_rows)).await;
    let fork = fork(&pool, "tf", &parent, Some(rowids[2])).await;
    seed(&pool, &fork.id, Some("self"), &users(&[padding(2_000)])).await;

    let dropped = truncate(&pool, &fork.id, 1_000).await;
    assert_eq!(dropped, 0, "a fork's inherited rows are not ours to drop");
    assert_eq!(
        db::get_own_history_rowids(&pool, &fork.id)
            .await
            .unwrap()
            .len(),
        1,
        "the fork's own history is untouched"
    );
}

#[tokio::test]
async fn force_truncate_writes_nothing_when_already_under_threshold() {
    // A "0 dropped" marker would grow the history and churn every rowid.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "small", None).await;
    let before = seed(&pool, &agent.id, Some("self"), &users(&["tiny".into()])).await;

    assert_eq!(truncate(&pool, &agent.id, 5_000).await, 0);
    assert_eq!(
        db::get_own_history_rowids(&pool, &agent.id).await.unwrap(),
        before,
        "reporting 0 must mean nothing was written"
    );
}

#[tokio::test]
async fn replace_history_prefix_with_summary_keeps_tail_verbatim() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "compact-tail", None).await;
    let (u, a) = (ChatMessage::user, ChatMessage::assistant);
    let rows = [u("u1"), a("a1"), u("u2"), a("a2"), a("a3-final")];
    let rowids = seed(&pool, &agent.id, None, &rows).await;
    assert_eq!(rowids.len(), 5);

    let summary = a("[COMPACTED HISTORY] summary text");
    db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, rowids[3])
        .await
        .unwrap();

    let view = db::get_history_messages(&pool, &agent.id).await.unwrap();
    assert_eq!(view[0].role, ChatRole::Assistant);
    assert_eq!(
        texts(&pool, &agent.id).await,
        ["[COMPACTED HISTORY] summary text", "a2", "a3-final"]
    );
    let remaining = history_len(&pool, &agent.id).await;
    assert_eq!(remaining, 3, "pre-tail rows are gone");
}

#[test]
fn summary_banner_carries_pretail_token_count() {
    let text = format_summary_message(12_345, "summary body here")
        .content
        .joined_texts()
        .expect("text part");
    assert!(
        text.contains("12345 tokens compressed"),
        "banner must name the pre-tail token count; got: {text}"
    );
    assert!(text.contains("summary body here"));
}

#[tokio::test]
async fn summary_created_at_sorts_before_tail_timestamps() {
    // Clients display tail timestamps; a `now()` summary would render newer.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "ts-order", None).await;
    let (u, a) = (ChatMessage::user, ChatMessage::assistant);
    let rowids = seed(
        &pool,
        &agent.id,
        Some("user"),
        &[u("u1"), a("a1"), u("u2"), a("a2")],
    )
    .await;
    let tail_start = rowids[2].to_string();
    let earliest_tail_ts: i64 = scalar(
        &pool,
        "SELECT MIN(created_at) FROM agent_history WHERE agent_id = ? AND rowid >= ?",
        &[&agent.id, &tail_start],
    )
    .await;

    db::replace_history_prefix_with_summary(&pool, &agent.id, &a("summary"), rowids[2])
        .await
        .unwrap();

    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, created_at FROM agent_history WHERE agent_id = ? ORDER BY created_at ASC",
    )
    .bind(&agent.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3, "expected [summary, a1, a2] after compaction");
    let (summary_ts, first_tail_ts) = (rows[0].1, rows[1].1);
    assert!(
        summary_ts < first_tail_ts,
        "summary ts {summary_ts} must sort before first tail ts {first_tail_ts}",
    );
    assert_eq!(
        summary_ts,
        earliest_tail_ts - 1,
        "summary ts must be one less than the preserved earliest tail ts"
    );
}

#[tokio::test]
async fn replace_history_prefix_rejects_non_positive_rowid() {
    // Bad rowids must error, not silently degrade to whole-replace/no-op.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "rowid-guard", None).await;
    seed(&pool, &agent.id, Some("user"), &users(&["x".into()])).await;
    let summary = ChatMessage::assistant("S");
    let err = db::replace_history_prefix_with_summary(&pool, &agent.id, &summary, 0)
        .await
        .expect_err("zero rowid must be rejected");
    let msg = format!("{err}");
    assert!(
        msg.contains("non-positive"),
        "expected error to name non-positive rowid; got: {msg}"
    );
}

#[tokio::test]
async fn compaction_reissues_seqs_above_the_precompaction_max() {
    // `seq` is never reused: clients dedup on it, so both replace paths must
    // issue seqs above every one already served.
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "seq-agent", None).await;
    let (u, a) = (ChatMessage::user, ChatMessage::assistant);
    let rowids = seed(
        &pool,
        &agent.id,
        Some("user"),
        &[u("u1"), a("a1"), u("u2"), a("a2")],
    )
    .await;
    let max_before_prefix = *rowids.last().unwrap();

    db::replace_history_prefix_with_summary(&pool, &agent.id, &a("summary"), rowids[2])
        .await
        .unwrap();
    let after_prefix = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    assert_eq!(after_prefix.len(), 3, "expected [summary, u2, a2]");
    assert!(
        after_prefix.iter().all(|r| *r > max_before_prefix),
        "prefix compaction must issue seqs above the pre-compaction max \
         ({max_before_prefix}); got {after_prefix:?}"
    );

    let max_before_full = *after_prefix.last().unwrap();
    db::replace_history_with_summary(&pool, &agent.id, &a("full summary"))
        .await
        .unwrap();
    let after_full = db::get_own_history_rowids(&pool, &agent.id).await.unwrap();
    assert_eq!(after_full.len(), 1);
    assert!(
        after_full[0] > max_before_full,
        "full compaction must issue a seq above the pre-compaction max \
         ({max_before_full}); got {after_full:?}"
    );
}

#[tokio::test]
async fn compaction_commit_rechecks_revision_after_waiting_for_the_writer_lock() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::create_pool(&saturn::config::DatabaseConfig {
        path: dir.path().join("race.db").to_string_lossy().into_owned(),
        max_connections: 4,
        ..Default::default()
    })
    .await
    .unwrap();
    db::run_migrations(&pool).await.unwrap();
    let agent = create_test_agent(&pool, "commit-window", None).await;
    let rows = users(&["oldest".into(), "middle".into(), "newest".into()]);
    seed(&pool, &agent.id, Some("user"), &rows).await;
    let snapshot = db::get_history_snapshot(&pool, &agent.id)
        .await
        .unwrap()
        .unwrap();

    let mut writer = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let changed = serde_json::to_string(&ChatMessage::user("same-count edit won")).unwrap();
    sqlx::query(
        "UPDATE agent_history SET message_json = ? WHERE agent_id = ? AND rowid = \
         (SELECT MIN(rowid) FROM agent_history WHERE agent_id = ?)",
    )
    .bind(changed)
    .bind(&agent.id)
    .bind(&agent.id)
    .execute(&mut *writer)
    .await
    .unwrap();

    let commit = tokio::spawn({
        let pool = pool.clone();
        let revision = snapshot.revision.clone();
        async move {
            db::commit_history_compaction(
                &pool,
                &revision,
                &ChatMessage::assistant("stale summary"),
                db::HistoryCompactionMode::WholeReplace,
            )
            .await
        }
    });
    // The commit has checked out its own connection (the writer holds the
    // other) and must now be parked behind the writer's lock.
    wait_until(
        "commit reaches the locked database",
        WAIT_DEADLINE,
        || async { commit.is_finished() || connections_in_use(&pool) >= 2 },
    )
    .await;
    assert!(
        !commit.is_finished(),
        "commit must wait behind the active writer"
    );
    sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();

    let error = commit
        .await
        .unwrap()
        .expect_err("fresh validation rejects stale snapshot");
    assert!(matches!(
        error,
        db::HistoryCommitError::Conflict {
            expected_rows: 3,
            actual_rows: 3
        }
    ));
    let rendered = format!(
        "{:?}",
        db::get_history_messages(&pool, &agent.id).await.unwrap()
    );
    assert!(rendered.contains("same-count edit won"), "{rendered}");
    assert!(!rendered.contains("stale summary"), "{rendered}");
}
