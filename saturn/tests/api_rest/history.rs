use crate::common::*;
use axum::http::StatusCode;
use tower::ServiceExt;

/// Seeds N history entries with increasing timestamps; returns their content.
async fn seed_history_with_timestamps(
    pool: &sqlx::SqlitePool,
    agent_id: &str,
    n: usize,
) -> Vec<String> {
    let mut messages = Vec::with_capacity(n);
    for i in 0..n {
        let ts = ((i + 1) * 10) as i64;
        let id = format!("hist-{}-{}", agent_id, i);
        let content = format!("entry-{}", i);
        let json = format!(r#"{{"role":"user","content":"{}"}}"#, content);
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, NULL, NULL, ?)",
        )
        .bind(&id)
        .bind(agent_id)
        .bind(&json)
        .bind(ts)
        .execute(pool)
        .await
        .unwrap();
        messages.push(content);
    }
    messages
}

#[tokio::test]
async fn history_order_desc_returns_most_recent_first() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?order=desc&limit=2", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // DESC: most recent (entry-4) first, then entry-3
    assert_eq!(arr[0]["content"], entries[4]);
    assert_eq!(arr[1]["content"], entries[3]);
    // created_at strictly decreasing
    assert!(arr[0]["created_at"].as_i64().unwrap() > arr[1]["created_at"].as_i64().unwrap());
}

#[tokio::test]
async fn history_order_desc_with_offset_returns_next_older_batch() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(get_req(
            &format!(
                "/api/v1/agents/{}/history?order=desc&limit=2&offset=2",
                agent.id
            ),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // Skipped entry-4, entry-3; got entry-2, entry-1
    assert_eq!(arr[0]["content"], entries[2]);
    assert_eq!(arr[1]["content"], entries[1]);
}

#[tokio::test]
async fn history_order_desc_returns_all_entries() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?order=desc&limit=10", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 5);
    for (i, item) in arr.iter().enumerate() {
        assert_eq!(item["content"], entries[4 - i]);
    }
}

#[tokio::test]
async fn history_order_invalid_returns_400() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?order=invalid", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Body here is axum's default Query rejection (plain text), not our
    // usual {error, code} JSON shape — kept simple via the HistoryOrder enum.
}

#[tokio::test]
async fn history_returns_404_for_missing_agent() {
    let (app, _pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();

    let resp = app
        .oneshot(get_req(
            "/api/v1/agents/00000000-0000-0000-0000-000000000000/history",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn history_order_uppercase_returns_400() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?order=ASC", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    // serde rejects uppercase since the enum uses #[serde(rename_all = "lowercase")]
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Regression: two byte-identical messages in the same epoch second both come back from REST with distinct ascending `seq` — identity is insertion order, not content or timestamp.
#[tokio::test]
async fn history_identical_entries_same_second_get_distinct_ascending_seq() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let msg = genai::chat::ChatMessage::user("same text");
    let first = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("system"))
        .await
        .unwrap();
    let second = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("system"))
        .await
        .unwrap();
    assert!(second.seq > first.seq, "rowids ascend per insertion");

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2, "both identical-content rows are returned");
    assert_eq!(
        arr[0]["content"], arr[1]["content"],
        "rows are byte-identical apart from seq"
    );
    assert!(arr[0]["content"].to_string().contains("same text"));
    assert_eq!(arr[0]["seq"].as_i64().unwrap(), first.seq);
    assert_eq!(arr[1]["seq"].as_i64().unwrap(), second.seq);
}

/// Ordering follows rowid (insertion order), not second-precision `created_at`: same-timestamp rows return in insertion order under `asc`, reversed under `desc`, each carrying `seq`.
#[tokio::test]
async fn history_order_follows_insertion_order_with_tied_timestamps() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;

    // Three rows with an identical created_at; rowid is the only tiebreak.
    for i in 0..3 {
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, message_id, from_label, created_at)
             VALUES (?, ?, ?, NULL, NULL, 1000)",
        )
        .bind(format!("tied-{}", i))
        .bind(&agent.id)
        .bind(format!(r#"{{"role":"user","content":"entry-{}"}}"#, i))
        .execute(&pool)
        .await
        .unwrap();
    }

    for (order, expected) in [
        ("asc", ["entry-0", "entry-1", "entry-2"]),
        ("desc", ["entry-2", "entry-1", "entry-0"]),
    ] {
        let resp = app
            .clone()
            .oneshot(get_req(
                &format!("/api/v1/agents/{}/history?order={}", agent.id, order),
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let arr = body.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        for (item, want) in arr.iter().zip(expected) {
            assert_eq!(item["content"], want, "order={}", order);
        }
        let seqs: Vec<Option<i64>> = arr.iter().map(|e| e["seq"].as_i64()).collect();
        assert!(
            seqs.iter().all(|s| s.is_some()),
            "seq present on every entry (order={})",
            order
        );
        let mut sorted = seqs.clone();
        sorted.sort();
        if order == "desc" {
            sorted.reverse();
        }
        assert_eq!(seqs, sorted, "seq follows the requested order ({})", order);
    }
}

#[tokio::test]
async fn history_order_empty_returns_400() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?order=", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    // Empty string isn't a valid HistoryOrder variant; serde rejects.
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn history_default_order_is_asc() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;

    let resp = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?limit=10", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 5);
    // Default ASC: oldest first
    for (i, item) in arr.iter().enumerate() {
        assert_eq!(item["content"], entries[i]);
    }
}

/// Regression: `seq` is never reused even after the table-max row is deleted (compaction deletes-then-reinserts). Without AUTOINCREMENT, SQLite hands the freed rowid to the next insert, colliding with a seq already served to deduping clients.
#[tokio::test]
async fn history_seq_never_reused_after_deleting_the_max_row() {
    let (_app, pool) = test_app().await;
    let agent = create_test_agent(&pool, "A", None).await;

    let msg = genai::chat::ChatMessage::user("m");
    let first = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();
    let second = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();

    // Delete the table-max row, then insert again.
    sqlx::query("DELETE FROM agent_history WHERE rowid = ?")
        .bind(second.seq)
        .execute(&pool)
        .await
        .unwrap();
    let third = saturn::db::append_history_message(&pool, &agent.id, &msg, None, Some("user"))
        .await
        .unwrap();

    assert!(third.seq > second.seq, "freed max seq must not be reissued");
    assert!(first.seq < second.seq);
}

#[tokio::test]
async fn history_cursor_is_exclusive_and_stable_across_appends() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let other = create_test_agent(&pool, "B", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 5).await;
    seed_history_with_timestamps(&pool, &other.id, 3).await;
    let response = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?limit=2&order=desc", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    let newest = body_json(response).await;
    let cursor = newest[1]["seq"].as_i64().unwrap();
    saturn::db::append_history_message(
        &pool,
        &agent.id,
        &genai::chat::ChatMessage::assistant("append"),
        None,
        Some("self"),
    )
    .await
    .unwrap();
    let response = app
        .clone()
        .oneshot(get_req(
            &format!(
                "/api/v1/agents/{}/history?limit=2&order=desc&before_seq={cursor}",
                agent.id
            ),
            &cookie,
        ))
        .await
        .unwrap();
    let older = body_json(response).await;
    assert_eq!(older[0]["content"], entries[2]);
    assert_eq!(older[1]["content"], entries[1]);
    let cursor = older[1]["seq"].as_i64().unwrap();
    let response = app
        .oneshot(get_req(
            &format!(
                "/api/v1/agents/{}/history?limit=2&order=desc&before_seq={cursor}",
                agent.id
            ),
            &cookie,
        ))
        .await
        .unwrap();
    let oldest = body_json(response).await;
    assert_eq!(oldest.as_array().unwrap().len(), 1);
    assert_eq!(oldest[0]["content"], entries[0]);
}

#[tokio::test]
async fn history_rejects_invalid_pagination() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    for query in [
        "offset=-1",
        "limit=-1",
        "limit=0",
        "limit=5000",
        "before_seq=0",
        "before_seq=-1",
        "before_seq=10&offset=1",
    ] {
        let response = app
            .clone()
            .oneshot(get_req(
                &format!("/api/v1/agents/{}/history?{query}", agent.id),
                &cookie,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["code"], "invalid_query_param");
    }
}

#[tokio::test]
async fn history_default_page_is_fifty_and_cursor_does_not_bypass_auth() {
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    seed_history_with_timestamps(&pool, &agent.id, 60).await;
    let response = app
        .clone()
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(body_json(response).await.as_array().unwrap().len(), 50);
    let response = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history?before_seq=10", agent.id),
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn history_ordering_and_cursor_use_agent_sequence_index_without_sorting() {
    let (_app, pool) = test_app().await;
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
    let (app, pool, cookie) = test_app_authed().await;
    let agent = create_test_agent(&pool, "A", None).await;
    let entries = seed_history_with_timestamps(&pool, &agent.id, 1).await;
    saturn::db::transition_agent_status(
        &pool,
        &agent.id,
        saturn::db::AgentStatus::Idle,
        saturn::db::AgentStatus::Terminated,
    )
    .await
    .unwrap();
    let response = app
        .oneshot(get_req(
            &format!("/api/v1/agents/{}/history", agent.id),
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await[0]["content"], entries[0]);
}
