//! Debug viewer contract: the history endpoint serves an agent's complete
//! stored transcript through `before_seq` keyset pages (limit + 1 probe,
//! newest first), keeping stored roles, tool records, compaction origin and
//! large outputs intact.
use crate::common::*;
use serde_json::{json, Value};

const LIMIT: usize = 50;

#[tokio::test]
async fn keyset_pages_cover_every_stored_row_exactly_once() {
    let (api, pool) = Api::authed().await;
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
        exec(
            &pool,
            "INSERT INTO agent_history (id, agent_id, message_json, created_at) VALUES (?, ?, ?, ?)",
            &[&format!("h-{i}"), &agent.id, &message.to_string(), &i.to_string()],
        )
        .await;
    }
    let compaction = "UPDATE agent_history SET origin = 'compaction' WHERE id = 'h-33'";
    exec(&pool, compaction, &[]).await;
    // Non-dense seqs, as after rewinds/compaction tails.
    let sql = "DELETE FROM agent_history WHERE agent_id = ? AND id IN ('h-10','h-11','h-90')";
    exec(&pool, sql, &[&agent.id]).await;
    // A row whose JSON no longer parses, exactly at the first page's probe
    // position: the server skips it after its SQL LIMIT, so the first page
    // comes back short (50 of 51). Paging must not read that as the start.
    let probe_seq: i64 = scalar(
        &pool,
        "SELECT rowid FROM agent_history WHERE agent_id = ? ORDER BY rowid DESC LIMIT 1 OFFSET ?",
        &[&agent.id, &LIMIT.to_string()],
    )
    .await;
    let corrupt = "UPDATE agent_history SET message_json = '{corrupt' WHERE rowid = ?";
    exec(&pool, corrupt, &[&probe_seq.to_string()]).await;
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
    let mut sizes = Vec::new();
    loop {
        let cursor = before.map_or_else(String::new, |s| format!("&before_seq={s}"));
        let uri = format!(
            "/api/v1/agents/{}/history?limit={}&order=desc{cursor}",
            agent.id,
            LIMIT + 1
        );
        let mut rows = api.get(&uri).await.ok().as_array().unwrap().clone();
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
        "corrupt probe row skipped: short first page"
    );
    assert_eq!(sizes.len(), 4);
    let seqs: Vec<i64> = seen.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, stored, "every stored row once, in stored order");
    // The corrupt row sits after the asserted rows, so only the h-10/h-11
    // deletions shift indices.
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
