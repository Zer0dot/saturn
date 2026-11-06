//! #341 debug viewer contract: the existing history endpoint serves an agent's complete
//! stored transcript through `before_seq` keyset pages (limit + 1 probe, newest first),
//! keeping stored roles/tool records/compaction origin and large outputs intact, and
//! only behind the authenticated API boundary.
use crate::common::*;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

const LIMIT: usize = 50;

#[tokio::test]
async fn keyset_pages_cover_every_stored_row_exactly_once() {
    let (app, pool) = test_app().await;
    let cookie = make_test_cookie(&app, "test_user").await.unwrap();
    let agent = create_test_agent(&pool, "Transcript", None).await;
    let big = "X".repeat(300_000);
    for i in 0..130 {
        let message = match i {
            64 => {
                json!({"role":"Assistant","content":[{"ToolCall":{"call_id":"c64","fn_name":"bash","fn_arguments":{"command":"cat big"}}}]})
            }
            65 => {
                json!({"role":"Tool","content":[{"ToolResponse":{"call_id":"c64","content":big}}]})
            }
            _ => {
                json!({"role": if i % 2 == 0 { "User" } else { "Assistant" }, "content":[{"Text": format!("row {i}")}]})
            }
        };
        let origin = if i == 33 { Some("compaction") } else { None };
        sqlx::query(
            "INSERT INTO agent_history (id, agent_id, message_json, created_at, origin) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(format!("h-{i}"))
        .bind(&agent.id)
        .bind(message.to_string())
        .bind(i as i64)
        .bind(origin)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Non-dense seqs, as after rewinds/compaction tails.
    sqlx::query("DELETE FROM agent_history WHERE agent_id = ? AND id IN ('h-10','h-11','h-90')")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    // A row whose stored JSON no longer parses, placed exactly at the first page's probe
    // position: the server skips it after its SQL LIMIT, so the first page comes back short
    // (50 of 51). Paging must not treat that as the start of history.
    let probe_seq: i64 = sqlx::query_scalar(
        "SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1 OFFSET ?",
    )
    .bind(&agent.id)
    .bind(LIMIT as i64)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE agent_history SET message_json = '{corrupt' WHERE rowid = ?")
        .bind(probe_seq)
        .execute(&pool)
        .await
        .unwrap();
    let stored: Vec<i64> =
        sqlx::query_scalar("SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid")
            .bind(&agent.id)
            .fetch_all(&pool)
            .await
            .unwrap();
    let stored: Vec<i64> = stored.into_iter().filter(|s| *s != probe_seq).collect();
    assert_eq!(stored.len(), 126);

    let mut seen: Vec<Value> = Vec::new();
    let mut before: Option<i64> = None;
    let mut pages = 0;
    let mut sizes = Vec::new();
    loop {
        let cursor = before.map_or_else(String::new, |s| format!("&before_seq={s}"));
        let uri = format!(
            "/api/v1/agents/{}/history?limit={}&order=desc{cursor}",
            agent.id,
            LIMIT + 1
        );
        let resp = app.clone().oneshot(get_req(&uri, &cookie)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut rows = body_json(resp).await.as_array().unwrap().clone();
        pages += 1;
        sizes.push(rows.len());
        // Viewer policy (debug_transcript::split_page): only an empty page ends paging.
        rows.truncate(LIMIT);
        let Some(oldest) = rows.last().and_then(|r| r["seq"].as_i64()) else {
            break;
        };
        before = Some(oldest);
        rows.reverse();
        rows.extend(seen);
        seen = rows;
    }
    assert_eq!(
        sizes[0], LIMIT,
        "corrupt probe row skipped → short first page"
    );
    assert_eq!(pages, 4);
    let seqs: Vec<i64> = seen.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, stored, "every stored row once, in stored order");
    // Corrupt row sits after the asserted rows, so only the h-10/h-11 deletions shift indices.
    assert!(seen[65]["seq"].as_i64().unwrap() < probe_seq);
    let by_id = |id: usize| &seen[id - if id > 11 { 2 } else { 0 }];
    assert_eq!(by_id(33)["origin"], "compaction");
    assert_eq!(by_id(64)["content"][0]["ToolCall"]["fn_name"], "bash");
    assert_eq!(by_id(65)["role"], "Tool");
    assert_eq!(
        by_id(65)["content"][0]["ToolResponse"]["content"]
            .as_str()
            .unwrap()
            .len(),
        big.len(),
        "large stored output is not truncated"
    );
}

#[tokio::test]
async fn stored_transcript_requires_an_authenticated_session() {
    let (app, pool) = test_app().await;
    let agent = create_test_agent(&pool, "Transcript", None).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/agents/{}/history?limit=51&order=desc",
                    agent.id
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
