//! `POST /agents/{id}/history/sync`: the checkpoint protocol, receipts and
//! the viewer/origin guards.

use crate::common::*;
use axum::http::{Method, StatusCode};
use genai::chat::ChatMessage;
use saturn::db;
use serde_json::{json, Value};

async fn sync(api: &Api, agent: &str, request: Value) -> Value {
    let uri = format!("/api/v1/agents/{agent}/history/sync");
    let reply = api.post(&uri, request).await;
    assert_eq!(reply.header("cache-control"), "no-store");
    reply.ok()
}

async fn append(pool: &sqlx::SqlitePool, agent: &str, message: Option<&str>) -> i64 {
    db::append_history_message(
        pool,
        agent,
        &ChatMessage::user("same words"),
        message,
        Some("user"),
    )
    .await
    .unwrap()
    .seq
}

#[tokio::test]
async fn sparse_append_overflow_and_older_keep_the_right_head() {
    let (api, pool) = Api::authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let other = create_test_agent(&pool, "B", None).await.id;
    let empty = sync(&api, &id, json!({})).await;
    assert_eq!(empty["mode"], "replace");
    assert_eq!(empty["checkpoint"]["seq"], "0");
    append(&pool, &other, None).await;
    let sql = "UPDATE sqlite_sequence SET seq = 9007199254740992 WHERE name = 'agent_history'";
    exec(&pool, sql, &[]).await;
    let mut seqs = Vec::new();
    for _ in 0..10 {
        append(&pool, &other, None).await;
        seqs.push(append(&pool, &id, None).await);
    }
    assert!(seqs[0] > (1 << 53));
    let tail = json!({"checkpoint":empty["checkpoint"],"limit":10});
    let exact = sync(&api, &id, tail.clone()).await;
    assert_eq!(exact["mode"], "append");
    assert_eq!(
        exact["rows"],
        Value::Array(
            db::get_history_entries(&pool, &id, 10, 0, db::HistoryOrder::Asc)
                .await
                .unwrap()
        )
    );
    assert_eq!(exact["checkpoint"]["seq"], seqs[9].to_string());
    append(&pool, &id, None).await;
    let overflow = sync(&api, &id, tail).await;
    assert_eq!(overflow["mode"], "replace");
    assert_eq!(overflow["older_cursor"], seqs[1].to_string());
    for _ in 0..11 {
        append(&pool, &id, None).await;
    }
    let older = sync(&api, &id, json!({"checkpoint":overflow["checkpoint"],"before_seq":overflow["older_cursor"],"limit":10})).await;
    assert_eq!(older["mode"], "older");
    assert_eq!(older["checkpoint"], overflow["checkpoint"]);
    assert_eq!(older["rows"], json!([exact["rows"][0]]));
    assert!(older["older_cursor"].is_null());
    let restarted = sync(&api, &id, json!({"checkpoint":{"boot":"previous-runtime","seq":older["checkpoint"]["seq"]},"before_seq":overflow["older_cursor"]})).await;
    assert_eq!(restarted["mode"], "replace");
    assert_eq!(restarted["rows"].as_array().unwrap().len(), 22);
}

#[tokio::test]
async fn unreadable_page_advances_to_readable_rows() {
    let (api, pool) = Api::authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let first = append(&pool, &id, None).await;
    for _ in 0..10 {
        append(&pool, &id, None).await;
    }
    exec(
        &pool,
        "UPDATE agent_history SET message_json = CASE WHEN seq%2=0 THEN '{' ELSE '{}' END WHERE seq > ?",
        &[&first.to_string()],
    )
    .await;
    let odd = json!({"role":"User", "content":"text", "message_id":false}).to_string();
    let sql = "UPDATE agent_history SET message_json = ? WHERE seq = ?";
    exec(&pool, sql, &[&odd, &(first + 1).to_string()]).await;
    let page = sync(&api, &id, json!({"limit":10})).await;
    assert_eq!(page["rows"], json!([]));
    let older = sync(
        &api,
        &id,
        json!({"checkpoint":page["checkpoint"],"before_seq":page["older_cursor"]}),
    )
    .await;
    assert_eq!(older["mode"], "older");
    assert_eq!(older["rows"][0]["seq"], first);
}

#[tokio::test]
async fn compaction_is_atomic_and_resequences_retained_tail() {
    let (api, pool) = Api::authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    append(&pool, &id, None).await;
    let last = append(&pool, &id, None).await;
    let before = sync(&api, &id, json!({})).await;
    let snapshot = db::get_history_snapshot(&pool, &id).await.unwrap().unwrap();
    let mode = db::HistoryCompactionMode::PrefixKeepTail {
        tail_start_seq: last,
    };
    let summary = ChatMessage::user("summary");
    exec(&pool, "CREATE TRIGGER fail_tail BEFORE INSERT ON agent_history WHEN NEW.from_label='user' BEGIN SELECT RAISE(ABORT,'fail tail'); END", &[]).await;
    assert!(
        db::commit_history_compaction(&pool, &snapshot.revision, &summary, mode)
            .await
            .is_err()
    );
    assert_eq!(sync(&api, &id, json!({})).await, before);
    exec(&pool, "DROP TRIGGER fail_tail", &[]).await;
    db::commit_history_compaction(&pool, &snapshot.revision, &summary, mode)
        .await
        .unwrap();
    let after = sync(
        &api,
        &id,
        json!({"checkpoint":before["checkpoint"],"before_seq":last.to_string()}),
    )
    .await;
    assert_eq!(after["mode"], "replace");
    assert!(after["rows"][0]["seq"].as_i64().unwrap() > last);
    assert_eq!(after["rows"][1]["content"], before["rows"][1]["content"]);
    db::revert_history_from_row_id(
        &pool,
        &Default::default(),
        &id,
        &db::get_history_row_id_by_seq(&pool, &id, after["rows"][0]["seq"].as_i64().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .await
    .unwrap();
    let gone = sync(&api, &id, json!({"checkpoint":after["checkpoint"]})).await;
    assert_eq!(gone["mode"], "replace");
    assert_eq!(gone["rows"], json!([]));
}

async fn send(api: &Api, id: &str) -> String {
    let uri = format!("/api/v1/agents/{id}/priority");
    let sent = api.post(&uri, json!({"payload":"same words"})).await;
    sent.is(StatusCode::CREATED)["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn receipts_are_private_and_independent_of_page_or_processing() {
    let (api, pool) = Api::authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let other = create_test_agent(&pool, "B", None).await.id;
    let foreign = Api::login(&api.app, "second").await;
    let recorded = send(&api, &id).await;
    let pending = send(&api, &id).await;
    let elsewhere = send(&api, &other).await;
    let theirs = send(&foreign, &id).await;
    append(&pool, &id, Some(&recorded)).await;
    for _ in 0..10 {
        append(&pool, &id, None).await;
    }
    let page = sync(&api, &id, json!({"limit":10})).await;
    let req = json!({"checkpoint":page["checkpoint"],"receipt_ids":[recorded,pending,elsewhere,theirs,"missing"]});
    let same = sync(&api, &id, req.clone()).await;
    assert_eq!(same["mode"], "same");
    assert_eq!(same["rows"], json!([]));
    assert_eq!(
        same["receipts"],
        json!({&recorded:"recorded",&pending:"pending",&elsewhere:"unknown",&theirs:"unknown","missing":"unknown"})
    );
    assert!(
        !db::get_message(&pool, &recorded)
            .await
            .unwrap()
            .unwrap()
            .processed
    );
    db::mark_messages_processed(&pool, &[recorded.clone(), pending.clone()])
        .await
        .unwrap();
    let stopped = sync(&api, &id, req.clone()).await;
    assert_eq!(stopped["receipts"][&pending], "processed");
    assert_eq!(stopped["receipts"][&recorded], "recorded");
    exec(&pool, "DELETE FROM messages WHERE id=?", &[&recorded]).await;
    let deleted = sync(&api, &id, req).await;
    assert_eq!(deleted["receipts"][&recorded], "unknown");
}

#[tokio::test]
async fn sync_requires_authority_and_rejects_invalid_bounds() {
    let (api, pool) = Api::authed().await;
    let me = api.get("/api/v1/me").await;
    assert_eq!(me.header("saturn-history-sync"), "1");
    let viewer = me.ok()["id"].as_str().unwrap().to_string();
    let id = create_test_agent(&pool, "A", None).await.id;
    let uri = format!("/api/v1/agents/{id}/history/sync");
    let missing = "/api/v1/agents/missing/history/sync";
    api.post(missing, json!({})).await.is(StatusCode::NOT_FOUND);
    let reply = Api::anon(&api.app).post(&uri, json!({})).await;
    reply.is(StatusCode::UNAUTHORIZED);
    for (header, value, status) in [
        ("saturn-history-viewer", "wrong", StatusCode::FORBIDDEN),
        ("saturn-history-viewer", viewer.as_str(), StatusCode::OK),
        ("Origin", "https://example.invalid", StatusCode::FORBIDDEN),
    ] {
        let mut request = json_req(Method::POST, &uri, &api.cookie, &json!({}));
        request.headers_mut().insert(header, value.parse().unwrap());
        assert_eq!(api.send(request).await.status, status, "{header}: {value}");
    }
    for invalid in [
        json!({"limit":9}),
        json!({"limit":51}),
        json!({"before_seq":"1"}),
        json!({"checkpoint":{"boot":"b","seq":"1"},"before_seq":"0"}),
        json!({"checkpoint":{"boot":"b","seq":"1"},"before_seq":"2"}),
        json!({"checkpoint":{"boot":"b","seq":"9223372036854775808"}}),
        json!({"checkpoint":{"boot":"b","seq":1}}),
        json!({"receipt_ids":[""]}),
        json!({"receipt_ids":["x","x"]}),
        json!({"receipt_ids":["é".repeat(65)]}),
        json!({"receipt_ids":(0..33).map(|n|n.to_string()).collect::<Vec<_>>()}),
    ] {
        let reply = api.post(&uri, invalid.clone()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{invalid}");
    }
}

#[tokio::test]
async fn failed_history_commits_never_publish_sequence_events() {
    let (app, pool, events) = test_app_with_events().await;
    let owner = Api::login(&app, "owner").await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let seq = append(&pool, &id, None).await;
    let mut tap = Tap::new(&events, &[&id]);
    // Deferred foreign keys fail at commit, not at the history statement.
    sqlx::raw_sql("CREATE TABLE fail_commit (ref TEXT REFERENCES agents(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_insert AFTER INSERT ON agent_history BEGIN INSERT INTO fail_commit VALUES ('missing'); END;
        CREATE TRIGGER fail_delete AFTER DELETE ON agent_history BEGIN INSERT INTO fail_commit VALUES ('missing'); END;").execute(&pool).await.unwrap();
    let uri = format!("/api/v1/agents/{id}");
    owner.put(&uri, json!({"title":"B"})).await.ok();
    let latest = db::get_latest_history_rowid(&pool, &id).await.unwrap();
    assert_eq!(latest, Some(seq));
    let revert = json!({"from_seq":seq});
    let reverted = owner.post(&format!("{uri}/revert"), revert).await;
    reverted.is(StatusCode::INTERNAL_SERVER_ERROR);
    let leaked = |event: &Value| {
        event["type"] == "agent_history_updated" || event["type"] == "history_reverted"
    };
    assert!(!tap.drain().iter().any(leaked));
    sqlx::raw_sql("DROP TRIGGER fail_insert")
        .execute(&pool)
        .await
        .unwrap();
    owner.put(&uri, json!({"title":"C"})).await.ok();
    assert!(tap.drain().iter().any(leaked), "the tap observes rows");
}

/// A row committed before the subscription is in the next sync; one emitted
/// after it also arrives live, under the same `seq`.
#[tokio::test]
async fn a_sync_after_subscribing_covers_rows_the_stream_skipped() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "reader").await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let message = ChatMessage::assistant("reply");
    let commit = || db::append_history_message(&pool, &id, &message, None, Some("self"));
    let skipped = commit().await.unwrap();
    events.emit_history(&id, &message, "self", &skipped);
    let racing = commit().await.unwrap();

    let mut client = SseClient::open(&api).await;
    client.subscribe(&[&id]).await.ok();
    client.next_named("agent.stream_snapshot").await;
    events.emit_history(&id, &message, "self", &racing);
    let page = sync(&api, &id, json!({})).await;
    let later = commit().await.unwrap();
    events.emit_history(&id, &message, "self", &later);

    let seqs = |rows: &[Value]| -> Vec<i64> {
        rows.iter()
            .map(|row| row["seq"].as_i64().unwrap())
            .collect()
    };
    let live: Vec<Value> = client
        .drain()
        .into_iter()
        .map(|mut event| event["entry"].take())
        .collect();
    let synced = page["rows"].as_array().unwrap();
    assert_eq!(seqs(synced), [skipped.seq, racing.seq]);
    assert_eq!(seqs(&live), [racing.seq, later.seq]);
    assert_eq!(live[0], synced[1], "both copies are the same row");
}
