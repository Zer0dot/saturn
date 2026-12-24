use axum::http::{Method, StatusCode};
use saturn::db::{self, AgentStatus};
use saturn::events::EventBus;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::collections::BTreeSet;

use crate::common::{
    agent_row, create_test_agent, exec, exec_tool, terminate, test_app_with_config, test_config,
    test_pool, Api, ToolResultExt,
};
use crate::support::set_status;

async fn search(pool: &SqlitePool, caller: &str, args: &Value) -> Value {
    exec_tool(pool, caller, "search_agents", args.clone())
        .await
        .ok()
}

async fn reviewer_fork(pool: &SqlitePool, title: &str, target: &str) -> db::Agent {
    db::create_ephemeral_agent(
        pool,
        title,
        Some("reviewer"),
        None,
        None,
        None,
        None,
        None,
        target,
        None,
    )
    .await
    .unwrap()
}

fn ids(result: &Value) -> BTreeSet<String> {
    let agents = result["agents"].as_array().unwrap();
    assert_eq!(result["status"], "success");
    assert_eq!(result["count"], agents.len());
    assert!(agents.iter().all(|a| a["status"] != "terminated"));
    agents
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn discovery_filters_terminated_but_keeps_all_live_statuses() {
    let pool = test_pool().await;
    let caller = create_test_agent(&pool, "visible caller", Some("reviewer")).await;
    let other = create_test_agent(&pool, "unrelated", Some("writer")).await;
    let mut live = BTreeSet::new();
    for status in [
        AgentStatus::Idle,
        AgentStatus::Executing,
        AgentStatus::Reconnecting,
        AgentStatus::Errored,
        AgentStatus::Terminated,
    ] {
        let agent = create_test_agent(
            &pool,
            &format!("visible {}", status.as_str()),
            Some("reviewer"),
        )
        .await;
        if status != AgentStatus::Idle {
            set_status(&pool, &agent.id, status.clone()).await;
        }
        if status != AgentStatus::Terminated {
            live.insert(agent.id);
        }
    }
    let fork = reviewer_fork(&pool, "visible fork", &caller.id).await;

    set_status(&pool, &fork.id, AgentStatus::Executing).await;
    let terminated_fork = reviewer_fork(&pool, "visible terminated fork", &caller.id).await;
    db::force_terminate_agent(&pool, &terminated_fork.id)
        .await
        .unwrap();

    for args in [
        json!({"query": "visible"}),
        json!({"role": "reviewer"}),
        json!({"query": "visible", "role": "reviewer"}),
    ] {
        assert_eq!(ids(&search(&pool, &caller.id, &args).await), live);
    }
    live.insert(other.id);
    assert_eq!(ids(&search(&pool, &caller.id, &json!({})).await), live);
    assert_eq!(
        agent_row(&pool, &fork.id).await.status,
        AgentStatus::Executing
    );
    assert_eq!(
        agent_row(&pool, &terminated_fork.id).await.status,
        AgentStatus::Terminated
    );
}

#[tokio::test]
async fn search_after_http_termination_filters_before_limit_and_preserves_history_row() {
    let mut config = test_config();
    config.workspace.enabled = false;
    let (app, pool) = test_app_with_config(config).await;
    let api = Api::login(&app, "operator").await;
    let caller = create_test_agent(&pool, "caller", None).await;
    let live = create_test_agent(&pool, "needle live", Some("specialist")).await;
    let terminated = create_test_agent(&pool, "needle terminated", Some("specialist")).await;
    exec(
        &pool,
        "UPDATE agents SET created_at = 1 WHERE id = ?",
        &[&live.id],
    )
    .await;
    assert_eq!(
        search(&pool, &caller.id, &json!({"role": "specialist"})).await["count"],
        2
    );

    let uri = format!("/api/v1/agents/{}/terminate", terminated.id);
    api.call(Method::POST, &uri, None).await.is(StatusCode::OK);
    assert_eq!(
        agent_row(&pool, &terminated.id).await.status,
        AgentStatus::Terminated
    );
    for args in [
        json!({"query": "needle", "limit": 1}),
        json!({"role": "specialist", "limit": 1}),
    ] {
        assert_eq!(
            ids(&search(&pool, &caller.id, &args).await),
            BTreeSet::from([live.id.clone()])
        );
    }
}

#[tokio::test]
async fn termination_committed_while_search_waits_is_seen_by_its_query() {
    let temp = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(temp.path().join("agents.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);
    let writer = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    db::run_migrations(&writer).await.unwrap();
    let caller = create_test_agent(&writer, "caller", None).await;
    let target = create_test_agent(&writer, "race target", Some("worker")).await;
    let reader = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let held = reader.acquire().await.unwrap();
    let args = json!({"query": "race", "role": "worker"});
    let mut pending = Box::pin(search(&reader, &caller.id, &args));
    assert!(futures::poll!(&mut pending).is_pending());

    let (events, _) = EventBus::channel(64);
    let outcome = terminate(&writer, &events, &target.id, "test").await;
    assert!(outcome.transitioned);
    drop(held);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
        .await
        .unwrap();
    assert!(ids(&result).is_empty());
}
