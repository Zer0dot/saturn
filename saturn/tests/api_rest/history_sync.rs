use crate::common::*;
use axum::{
    http::{Method, StatusCode},
    Router,
};
use genai::chat::ChatMessage;
use saturn::db;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn sync(app: &Router, cookie: &str, agent: &str, request: Value) -> Value {
    let res = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{agent}/history/sync"),
            cookie,
            &request,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    body_json(res).await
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
    let (app, pool, cookie) = test_app_authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let other = create_test_agent(&pool, "B", None).await.id;
    let empty = sync(&app, &cookie, &id, json!({})).await;
    assert_eq!(empty["mode"], "replace");
    assert_eq!(empty["checkpoint"]["seq"], "0");
    append(&pool, &other, None).await;
    sqlx::query("UPDATE sqlite_sequence SET seq = 9007199254740992 WHERE name = 'agent_history'")
        .execute(&pool)
        .await
        .unwrap();
    let mut seqs = Vec::new();
    for _ in 0..10 {
        append(&pool, &other, None).await;
        seqs.push(append(&pool, &id, None).await);
    }
    assert!(seqs[0] > (1 << 53));
    let tail = json!({"checkpoint":empty["checkpoint"],"limit":10});
    let exact = sync(&app, &cookie, &id, tail.clone()).await;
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
    let overflow = sync(&app, &cookie, &id, tail).await;
    assert_eq!(overflow["mode"], "replace");
    assert_eq!(overflow["older_cursor"], seqs[1].to_string());
    for _ in 0..11 {
        append(&pool, &id, None).await;
    }
    let older = sync(&app,&cookie,&id,json!({"checkpoint":overflow["checkpoint"],"before_seq":overflow["older_cursor"],"limit":10})).await;
    assert_eq!(older["mode"], "older");
    assert_eq!(older["checkpoint"], overflow["checkpoint"]);
    assert_eq!(older["rows"], json!([exact["rows"][0]]));
    assert!(older["older_cursor"].is_null());
    let restarted = sync(&app,&cookie,&id,json!({"checkpoint":{"boot":"previous-runtime","seq":older["checkpoint"]["seq"]},"before_seq":overflow["older_cursor"]})).await;
    assert_eq!(restarted["mode"], "replace");
    assert_eq!(restarted["rows"].as_array().unwrap().len(), 22);
}

#[tokio::test]
async fn unreadable_page_advances_to_readable_rows() {
    let (app, pool, cookie) = test_app_authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let first = append(&pool, &id, None).await;
    for _ in 0..10 {
        append(&pool, &id, None).await;
    }
    sqlx::query("UPDATE agent_history SET message_json = CASE WHEN seq%2=0 THEN '{' ELSE '{}' END WHERE seq > ?")
        .bind(first)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agent_history SET message_json = ? WHERE seq = ?")
        .bind(json!({"role":"User", "content":"text", "message_id":false}).to_string())
        .bind(first + 1)
        .execute(&pool)
        .await
        .unwrap();
    let page = sync(&app, &cookie, &id, json!({"limit":10})).await;
    assert_eq!(page["rows"], json!([]));
    let older = sync(
        &app,
        &cookie,
        &id,
        json!({"checkpoint":page["checkpoint"],"before_seq":page["older_cursor"]}),
    )
    .await;
    assert_eq!(older["mode"], "older");
    assert_eq!(older["rows"][0]["seq"], first);
}

#[tokio::test]
async fn compaction_is_atomic_and_resequences_retained_tail() {
    let (app, pool, cookie) = test_app_authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    append(&pool, &id, None).await;
    let last = append(&pool, &id, None).await;
    let before = sync(&app, &cookie, &id, json!({})).await;
    let snapshot = db::get_history_snapshot(&pool, &id).await.unwrap().unwrap();
    let mode = db::HistoryCompactionMode::PrefixKeepTail {
        tail_start_seq: last,
    };
    let summary = ChatMessage::user("summary");
    sqlx::query("CREATE TRIGGER fail_tail BEFORE INSERT ON agent_history WHEN NEW.from_label='user' BEGIN SELECT RAISE(ABORT,'fail tail'); END").execute(&pool).await.unwrap();
    assert!(
        db::commit_history_compaction(&pool, &snapshot.revision, &summary, mode)
            .await
            .is_err()
    );
    assert_eq!(sync(&app, &cookie, &id, json!({})).await, before);
    sqlx::query("DROP TRIGGER fail_tail")
        .execute(&pool)
        .await
        .unwrap();
    db::commit_history_compaction(&pool, &snapshot.revision, &summary, mode)
        .await
        .unwrap();
    let after = sync(
        &app,
        &cookie,
        &id,
        json!({"checkpoint":before["checkpoint"],"before_seq":last.to_string()}),
    )
    .await;
    assert_eq!(after["mode"], "replace");
    assert!(after["rows"][0]["seq"].as_i64().unwrap() > last);
    assert_eq!(after["rows"][1]["content"], before["rows"][1]["content"]);
    db::revert_history_from_row_id(
        &pool,
        &id,
        &db::get_history_row_id_by_seq(&pool, &id, after["rows"][0]["seq"].as_i64().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .await
    .unwrap();
    let gone = sync(
        &app,
        &cookie,
        &id,
        json!({"checkpoint":after["checkpoint"]}),
    )
    .await;
    assert_eq!(gone["mode"], "replace");
    assert_eq!(gone["rows"], json!([]));
}

async fn send(app: &Router, cookie: &str, id: &str) -> String {
    let res = app
        .clone()
        .oneshot(json_req(
            Method::POST,
            &format!("/api/v1/agents/{id}/priority"),
            cookie,
            &json!({"payload":"same words"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    body_json(res).await["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn receipts_are_private_and_independent_of_page_or_processing() {
    let (app, pool, cookie) = test_app_authed().await;
    let id = create_test_agent(&pool, "A", None).await.id;
    let other = create_test_agent(&pool, "B", None).await.id;
    let foreign = make_test_cookie(&app, "second").await.unwrap();
    let recorded = send(&app, &cookie, &id).await;
    let pending = send(&app, &cookie, &id).await;
    let elsewhere = send(&app, &cookie, &other).await;
    let theirs = send(&app, &foreign, &id).await;
    append(&pool, &id, Some(&recorded)).await;
    for _ in 0..10 {
        append(&pool, &id, None).await;
    }
    let page = sync(&app, &cookie, &id, json!({"limit":10})).await;
    let req = json!({"checkpoint":page["checkpoint"],"receipt_ids":[recorded,pending,elsewhere,theirs,"missing"]});
    let same = sync(&app, &cookie, &id, req.clone()).await;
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
    let stopped = sync(&app, &cookie, &id, req.clone()).await;
    assert_eq!(stopped["receipts"][&pending], "processed");
    assert_eq!(stopped["receipts"][&recorded], "recorded");
    sqlx::query("DELETE FROM messages WHERE id=?")
        .bind(&recorded)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        sync(&app, &cookie, &id, req).await["receipts"][&recorded],
        "unknown"
    );
}

#[tokio::test]
async fn sync_requires_authority_and_rejects_invalid_bounds() {
    let (app, pool, cookie) = test_app_authed().await;
    let me = app
        .clone()
        .oneshot(get_req("/api/v1/me", &cookie))
        .await
        .unwrap();
    assert_eq!(me.headers()["saturn-history-sync"], "1");
    let id = create_test_agent(&pool, "A", None).await.id;
    let uri = format!("/api/v1/agents/{id}/history/sync");
    let request = |body| json_req(Method::POST, &uri, &cookie, &body);
    let missing = json_req(
        Method::POST,
        "/api/v1/agents/missing/history/sync",
        &cookie,
        &json!({}),
    );
    assert_eq!(
        app.clone().oneshot(missing).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let mut anonymous = request(json!({}));
    anonymous.headers_mut().remove("Cookie");
    assert_eq!(
        app.clone().oneshot(anonymous).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let mut switched = request(json!({}));
    switched
        .headers_mut()
        .insert("saturn-history-viewer", "wrong".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(switched).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let mut expected = request(json!({}));
    expected.headers_mut().insert(
        "saturn-history-viewer",
        body_json(me).await["id"].as_str().unwrap().parse().unwrap(),
    );
    assert_eq!(
        app.clone().oneshot(expected).await.unwrap().status(),
        StatusCode::OK
    );
    let mut foreign = request(json!({}));
    foreign
        .headers_mut()
        .insert("Origin", "https://example.invalid".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(foreign).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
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
        assert_eq!(
            app.clone()
                .oneshot(request(invalid))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn failed_history_commits_never_publish_sequence_events() {
    use saturn::events::SystemEvent;
    let (app, pool, events) = test_app_with_events().await;
    let cookie = make_test_cookie(&app, "owner").await.unwrap();
    let id = create_test_agent(&pool, "A", None).await.id;
    let seq = append(&pool, &id, None).await;
    let mut rx = events.subscribe();
    // Deferred foreign keys fail at commit, not at the history statement.
    sqlx::raw_sql("CREATE TABLE fail_commit (ref TEXT REFERENCES agents(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_insert AFTER INSERT ON agent_history BEGIN INSERT INTO fail_commit VALUES ('missing'); END;
        CREATE TRIGGER fail_delete AFTER DELETE ON agent_history BEGIN INSERT INTO fail_commit VALUES ('missing'); END;").execute(&pool).await.unwrap();
    let uri = format!("/api/v1/agents/{id}");
    let renamed = app
        .clone()
        .oneshot(json_req(Method::PUT, &uri, &cookie, &json!({"title":"B"})))
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(
        db::get_latest_history_rowid(&pool, &id).await.unwrap(),
        Some(seq)
    );
    let reverted = app
        .oneshot(json_req(
            Method::POST,
            &format!("{uri}/revert"),
            &cookie,
            &json!({"from_seq":seq}),
        ))
        .await
        .unwrap();
    assert_eq!(reverted.status(), StatusCode::INTERNAL_SERVER_ERROR);
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(
            event,
            SystemEvent::AgentHistoryUpdated { .. } | SystemEvent::HistoryReverted { .. }
        ));
    }
}
