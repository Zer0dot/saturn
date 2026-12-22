//! `GET /agents/{id}/history`: ordering by insertion, `seq` identity,
//! keyset paging and query validation.

use crate::common::*;
use axum::http::StatusCode;
use genai::chat::ChatMessage;
use saturn::db;
use serde_json::Value;

/// Seeds `n` user rows `entry-{i}` with increasing timestamps.
async fn seed_history(pool: &sqlx::SqlitePool, agent_id: &str, n: usize) -> Vec<String> {
    let mut entries = Vec::with_capacity(n);
    for i in 0..n {
        let content = format!("entry-{i}");
        let json = format!(r#"{{"role":"user","content":"{content}"}}"#);
        let ts = ((i + 1) * 10).to_string();
        exec(
            pool,
            "INSERT INTO agent_history (id, agent_id, message_json, created_at)
             VALUES (?, ?, ?, ?)",
            &[&format!("hist-{agent_id}-{i}"), agent_id, &json, &ts],
        )
        .await;
        entries.push(content);
    }
    entries
}

async fn history(api: &Api, agent_id: &str, query: &str) -> Vec<Value> {
    let uri = format!("/api/v1/agents/{agent_id}/history?{query}");
    let body = api.get(&uri).await.ok();
    body.as_array().unwrap().clone()
}

#[tokio::test]
async fn history_pages_in_the_requested_order() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history(&pool, &agent.id, 5).await;
    for (query, expected) in [
        ("order=desc&limit=2", vec![4, 3]),
        ("order=desc&limit=2&offset=2", vec![2, 1]),
        ("order=desc&limit=10", vec![4, 3, 2, 1, 0]),
        ("limit=10", vec![0, 1, 2, 3, 4]),
    ] {
        let rows = history(&api, &agent.id, query).await;
        let contents: Vec<_> = rows.iter().map(|row| &row["content"]).collect();
        let wanted: Vec<_> = expected.iter().map(|&i| &entries[i]).collect();
        assert_eq!(contents, wanted, "{query}");
        let times: Vec<i64> = rows
            .iter()
            .map(|r| r["created_at"].as_i64().unwrap())
            .collect();
        let desc = query.contains("desc");
        let ordered = times.windows(2).all(|w| (w[0] > w[1]) == desc);
        assert!(ordered, "{query}: created_at strictly follows the order");
    }
}

#[tokio::test]
async fn history_rejects_invalid_query_params() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    for (query, code) in [
        ("offset=-1", Some("invalid_query_param")),
        ("limit=-1", Some("invalid_query_param")),
        ("limit=0", Some("invalid_query_param")),
        ("limit=5000", Some("invalid_query_param")),
        ("before_seq=0", Some("invalid_query_param")),
        ("before_seq=-1", Some("invalid_query_param")),
        ("before_seq=10&offset=1", Some("invalid_query_param")),
        // `order` is a lowercase enum; axum's plain-text Query rejection.
        ("order=invalid", None),
        ("order=ASC", None),
        ("order=", None),
    ] {
        let reply = api
            .get(&format!("/api/v1/agents/{}/history?{query}", agent.id))
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{query}");
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{query}");
        }
    }
}

#[tokio::test]
async fn history_returns_404_for_missing_agent() {
    let (api, _pool) = Api::authed().await;
    let uri = "/api/v1/agents/00000000-0000-0000-0000-000000000000/history";
    api.get(uri).await.code(StatusCode::NOT_FOUND, "not_found");
}

/// Identity is insertion order, not content or timestamp: two byte-identical
/// messages in the same second come back with distinct ascending `seq`.
#[tokio::test]
async fn history_identical_entries_same_second_get_distinct_ascending_seq() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let msg = ChatMessage::user("same text");
    let mut seqs = Vec::new();
    for _ in 0..2 {
        let row = db::append_history_message(&pool, &agent.id, &msg, None, Some("system"))
            .await
            .unwrap();
        seqs.push(row.seq);
    }
    assert!(seqs[1] > seqs[0], "rowids ascend per insertion");

    let rows = history(&api, &agent.id, "").await;
    assert_eq!(rows.len(), 2, "both identical-content rows are returned");
    assert_eq!(rows[0]["content"], rows[1]["content"]);
    assert!(rows[0]["content"].to_string().contains("same text"));
    let served: Vec<_> = rows.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
    assert_eq!(served, seqs);
}

/// Ordering follows rowid, not second-precision `created_at`: same-timestamp
/// rows return in insertion order under `asc`, reversed under `desc`.
#[tokio::test]
async fn history_order_follows_insertion_order_with_tied_timestamps() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    for i in 0..3 {
        let json = format!(r#"{{"role":"user","content":"entry-{i}"}}"#);
        exec(
            &pool,
            "INSERT INTO agent_history (id, agent_id, message_json, created_at)
             VALUES (?, ?, ?, 1000)",
            &[&format!("tied-{i}"), &agent.id, &json],
        )
        .await;
    }

    for (order, expected) in [
        ("asc", ["entry-0", "entry-1", "entry-2"]),
        ("desc", ["entry-2", "entry-1", "entry-0"]),
    ] {
        let rows = history(&api, &agent.id, &format!("order={order}")).await;
        let contents: Vec<_> = rows.iter().map(|row| &row["content"]).collect();
        assert_eq!(contents, expected, "order={order}");
        let seqs: Vec<Option<i64>> = rows.iter().map(|e| e["seq"].as_i64()).collect();
        assert!(
            seqs.iter().all(Option::is_some),
            "seq on every entry ({order})"
        );
        let mut sorted = seqs.clone();
        sorted.sort();
        if order == "desc" {
            sorted.reverse();
        }
        assert_eq!(seqs, sorted, "seq follows the requested order ({order})");
    }
}

/// Compaction deletes then reinserts; without AUTOINCREMENT SQLite reissues
/// the freed max rowid, colliding with a seq clients already deduplicate on.
#[tokio::test]
async fn history_seq_never_reused_after_deleting_the_max_row() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let msg = ChatMessage::user("m");
    let append = || db::append_history_message(&pool, &agent.id, &msg, None, Some("user"));
    let first = append().await.unwrap();
    let second = append().await.unwrap();

    let max = second.seq.to_string();
    exec(&pool, "DELETE FROM agent_history WHERE rowid = ?", &[&max]).await;
    let third = append().await.unwrap();
    assert!(third.seq > second.seq, "freed max seq must not be reissued");
    assert!(first.seq < second.seq);
}

#[tokio::test]
async fn history_cursor_is_exclusive_and_stable_across_appends() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let other = create_test_agent(&pool, "B", None).await;
    let entries = seed_history(&pool, &agent.id, 5).await;
    seed_history(&pool, &other.id, 3).await;
    let page = |cursor: i64| format!("limit=2&order=desc&before_seq={cursor}");

    let newest = history(&api, &agent.id, "limit=2&order=desc").await;
    let msg = ChatMessage::assistant("append");
    db::append_history_message(&pool, &agent.id, &msg, None, Some("self"))
        .await
        .unwrap();
    let older = history(&api, &agent.id, &page(newest[1]["seq"].as_i64().unwrap())).await;
    assert_eq!(older[0]["content"], entries[2]);
    assert_eq!(older[1]["content"], entries[1]);
    let oldest = history(&api, &agent.id, &page(older[1]["seq"].as_i64().unwrap())).await;
    assert_eq!(oldest.len(), 1);
    assert_eq!(oldest[0]["content"], entries[0]);
}

#[tokio::test]
async fn history_default_page_is_fifty_and_paging_does_not_bypass_auth() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    seed_history(&pool, &agent.id, 60).await;
    assert_eq!(history(&api, &agent.id, "").await.len(), 50);
    for query in ["before_seq=10", "limit=51&order=desc"] {
        let uri = format!("/api/v1/agents/{}/history?{query}", agent.id);
        let reply = Api::anon(&api.app).get(&uri).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{query}");
    }
}

#[tokio::test]
async fn history_ordering_and_cursor_use_agent_sequence_index_without_sorting() {
    let pool = test_pool().await;
    for (bound, direction) in [("", "ASC"), ("", "DESC"), (" AND seq < 12345", "DESC")] {
        let query = format!(
            "EXPLAIN QUERY PLAN SELECT message_json, created_at, from_label, seq FROM agent_history
             WHERE agent_id = 'agent' {bound} ORDER BY seq {direction} LIMIT 50 OFFSET 0"
        );
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(&query).fetch_all(&pool).await.unwrap();
        let details = plan
            .iter()
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(details.contains("idx_agent_history_seq"), "{details}");
        assert!(!details.contains("TEMP B-TREE"), "{details}");
        if !bound.is_empty() {
            assert!(details.contains("seq<?"), "{details}");
        }
    }
}

#[tokio::test]
async fn terminated_agent_history_remains_readable() {
    let (api, pool) = Api::authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history(&pool, &agent.id, 1).await;
    db::transition_agent_status(
        &pool,
        &agent.id,
        db::AgentStatus::Idle,
        db::AgentStatus::Terminated,
    )
    .await
    .unwrap();
    assert_eq!(history(&api, &agent.id, "").await[0]["content"], entries[0]);
}
