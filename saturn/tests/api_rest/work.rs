//! Production-shell navigation reads: `GET /me/recent` (the user's own sends
//! only) and `GET /work` (open agent→agent waits, forks attributed to parents).

use crate::common::{create_test_agent, create_test_callback, exec, fork, test_app, Api};
use axum::http::StatusCode;
use saturn::db::{self, MessageSender};
use serde_json::{json, Value};
use sqlx::SqlitePool;

async fn user_send(user: &Api, agent_id: &str) {
    let uri = format!("/api/v1/agents/{agent_id}/inbox");
    let reply = user.post(&uri, json!({ "payload": "hi" })).await;
    assert!(reply.status.is_success(), "send: {}", reply.status);
}

/// Pin every message to `agent_id` at `secs`, so ordering doesn't depend on
/// the wall clock's second boundary.
async fn backdate(pool: &SqlitePool, agent_id: &str, secs: &str) {
    let sql = "UPDATE messages SET created_at = ? WHERE to_agent = ?";
    exec(pool, sql, &[secs, agent_id]).await;
}

async fn terminate_row(pool: &SqlitePool, agent_id: &str) {
    let sql = "UPDATE agents SET status = 'terminated' WHERE id = ?";
    exec(pool, sql, &[agent_id]).await;
}

fn recent_ids(body: &Value) -> Vec<String> {
    body.as_array()
        .unwrap()
        .iter()
        .map(|r| r["agent_id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn recent_lists_user_sends_newest_first_and_ignores_background_traffic() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let bob = Api::login(&app, "bob").await;
    let a = create_test_agent(&pool, "recent-a", None).await;
    let b = create_test_agent(&pool, "recent-b", None).await;
    let c = create_test_agent(&pool, "recent-c", None).await;
    let quiet = create_test_agent(&pool, "recent-quiet", None).await;
    let gone = create_test_agent(&pool, "recent-gone", None).await;

    let body = alice.get("/api/v1/me/recent").await.ok();
    assert_eq!(body, json!([]), "no sends yet");

    user_send(&alice, &a.id).await;
    backdate(&pool, &a.id, "1000").await;
    user_send(&alice, &b.id).await;
    backdate(&pool, &b.id, "2000").await;
    user_send(&alice, &gone.id).await;
    user_send(&bob, &c.id).await;
    // Background traffic that must never surface or reorder: agent, system.
    for sender in [MessageSender::Agent(b.id.clone()), MessageSender::System] {
        db::create_message(&pool, db::NewMessage::new(&sender, &quiet.id, "bg"))
            .await
            .unwrap();
    }
    terminate_row(&pool, &gone.id).await;

    let body = alice.get("/api/v1/me/recent").await.ok();
    assert_eq!(recent_ids(&body), [b.id.as_str(), a.id.as_str()]);
    assert_eq!(body[0]["last_sent_at"], "1970-01-01T00:33:20Z");

    // A newer send moves A to the top; limit trims.
    user_send(&alice, &a.id).await;
    let body = alice.get("/api/v1/me/recent?limit=1").await.ok();
    assert_eq!(recent_ids(&body), [a.id.as_str()]);

    let body = bob.get("/api/v1/me/recent").await.ok();
    assert_eq!(recent_ids(&body), [c.id.as_str()], "per-user");

    for bad in ["0", "101", "-1"] {
        let reply = alice.get(&format!("/api/v1/me/recent?limit={bad}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "limit={bad}");
    }
}

#[tokio::test]
async fn work_returns_open_agent_waits_with_forks_attributed_to_parents() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let body = alice.get("/api/v1/work").await.ok();
    assert_eq!(body, json!({ "agents": [], "edges": [] }));

    let atlas = create_test_agent(&pool, "atlas", None).await;
    let rev = create_test_agent(&pool, "reviewer", None).await;
    let ui = create_test_agent(&pool, "ui", None).await;
    let dead = create_test_agent(&pool, "dead", None).await;

    // atlas → reviewer (twice: duplicates kept), reviewer → ui via a fork
    // of ui, and ui's fork → reviewer (cycle reviewer ⇄ ui).
    let e1 = create_test_callback(&pool, &atlas.id, Some(&rev.id), 30).await;
    let e2 = create_test_callback(&pool, &atlas.id, Some(&rev.id), 30).await;
    let ui_fork = fork(&pool, &ui.title, &ui, None).await;
    let e3 = create_test_callback(&pool, &rev.id, Some(&ui_fork.id), 30).await;
    let e4 = create_test_callback(&pool, &ui_fork.id, Some(&rev.id), 30).await;
    // Excluded: resolved, self-edge via own fork, user ask, terminated end.
    let done = create_test_callback(&pool, &atlas.id, Some(&ui.id), 30).await;
    db::fulfill_callback(&pool, &done.id).await.unwrap();
    let atlas_fork = fork(&pool, &atlas.title, &atlas, None).await;
    create_test_callback(&pool, &atlas.id, Some(&atlas_fork.id), 30).await;
    db::create_callback(
        &pool,
        db::NewCallback::new(&MessageSender::User("u".into()), Some(&ui.id), 30),
    )
    .await
    .unwrap();
    create_test_callback(&pool, &dead.id, Some(&ui.id), 30).await;
    terminate_row(&pool, &dead.id).await;
    let executing = "UPDATE agents SET status = 'executing' WHERE id = ?";
    exec(&pool, executing, &[&ui.id]).await;

    let body = alice.get("/api/v1/work").await.ok();
    let mut edges: Vec<(String, String, String)> = body["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            assert!(e["created_at"].as_str().unwrap().ends_with('Z'));
            (
                e["callback_id"].as_str().unwrap().into(),
                e["from"].as_str().unwrap().into(),
                e["to"].as_str().unwrap().into(),
            )
        })
        .collect();
    edges.sort();
    let mut want = vec![
        (e1.id, atlas.id.clone(), rev.id.clone()),
        (e2.id, atlas.id.clone(), rev.id.clone()),
        (e3.id, rev.id.clone(), ui.id.clone()),
        (e4.id, ui.id.clone(), rev.id.clone()),
    ];
    want.sort();
    assert_eq!(edges, want);

    let mut agents: Vec<Value> = body["agents"].as_array().unwrap().clone();
    agents.sort_by_key(|a| a["name"].as_str().unwrap().to_string());
    assert_eq!(
        agents,
        [
            json!({ "id": atlas.id, "name": "atlas", "status": "idle" }),
            json!({ "id": rev.id, "name": "reviewer", "status": "idle" }),
            json!({ "id": ui.id, "name": "ui", "status": "executing" }),
        ]
    );
}

#[tokio::test]
async fn schedule_summary_carries_next_run_and_enabled() {
    let (app, pool) = test_app().await;
    let alice = Api::login(&app, "alice").await;
    let agent = create_test_agent(&pool, "sched-owner", None).await;
    for (id, enabled, next) in [("s-on", true, "86400"), ("s-off", false, "60")] {
        let config = json!({ "cron": "0 0 0 * * *", "message": "m", "enabled": enabled });
        exec(
            &pool,
            "INSERT INTO integrations (id, kind, node_type, title, config, created_by_kind, created_by_id, next_fire_at, created_at, updated_at)
             VALUES (?, 'schedule', 'schedule', ?, ?, 'agent', ?, ?, 1, 1)",
            &[id, id, &config.to_string(), &agent.id, next],
        )
        .await;
        exec(
            &pool,
            "INSERT INTO agent_integrations (id, agent_id, integration_id, created_at) VALUES (?, ?, ?, 1)",
            &[&format!("ai-{id}"), &agent.id, id],
        )
        .await;
    }
    let uri = format!("/api/v1/agents/{}/integrations", agent.id);
    let body = alice.get(&uri).await.ok();
    let by_id = |id: &str| {
        let rows = body.as_array().unwrap();
        rows.iter().find(|r| r["id"] == id).unwrap().clone()
    };
    let on = by_id("s-on");
    assert_eq!(on["enabled"], true);
    assert_eq!(on["next_run_at"], "1970-01-02T00:00:00Z");
    let off = by_id("s-off");
    assert_eq!(off["enabled"], false);
    assert_eq!(off["next_run_at"], Value::Null, "paused: no next run");
}
