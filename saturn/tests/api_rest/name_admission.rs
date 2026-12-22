use crate::common::{test_app_with_config_and_state, test_config, Api};
use axum::http::StatusCode;
use saturn::{api, db};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

async fn assert_raced_login_conflicts(agent_wins: bool) {
    let tmp = tempfile::TempDir::new().unwrap();
    let releases = Arc::new(AtomicUsize::new(0));
    let count = releases.clone();
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .min_connections(2)
        .after_release(move |_, _| {
            let count = count.clone();
            Box::pin(async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            })
        })
        .connect_with(
            SqliteConnectOptions::new()
                .filename(tmp.path().join("admission.db"))
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    db::run_migrations(&pool).await.unwrap();
    db::ensure_system_user(&pool).await.unwrap();
    let (_, mut state) = test_app_with_config_and_state(test_config()).await;
    state.pool = pool.clone();
    let app = api::router(state);
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.num_idle() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("setup connections returned");

    let mut winner = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    if agent_wins {
        sqlx::query("INSERT INTO agents (id,title,status,last_activity,created_at) VALUES ('winner-agent','MiXeD','idle',0,0)")
            .execute(&mut *winner).await.unwrap();
    } else {
        sqlx::query(
            "INSERT INTO users (id,display_name,created_at) VALUES ('winner-user','MiXeD',0)",
        )
        .execute(&mut *winner)
        .await
        .unwrap();
    }
    releases.store(0, Ordering::SeqCst);
    let body = json!({"display_name": "mixed"});
    let login = tokio::spawn(async move { Api::anon(&app).post("/api/v1/login", body).await });
    // All three pre-admission SELECTs finish before the writer becomes visible.
    tokio::time::timeout(Duration::from_secs(5), async {
        while releases.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("login passed its prechecks and is awaiting serialized admission");
    assert!(!login.is_finished());
    winner.commit().await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), login)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.headers.get("set-cookie").is_none());
    reply.code(StatusCode::CONFLICT, "name_collision");
    assert!(db::get_user_by_name(&pool, "mixed")
        .await
        .unwrap()
        .is_none());
    if agent_wins {
        assert!(db::get_user_by_name(&pool, "MiXeD")
            .await
            .unwrap()
            .is_none());
        let agent = db::get_agent(&pool, "winner-agent").await.unwrap().unwrap();
        assert_eq!(agent.title, "MiXeD");
    } else {
        let user = db::get_user_by_name(&pool, "MiXeD").await.unwrap().unwrap();
        assert_eq!(user.id, "winner-user");
    }
}

#[tokio::test]
async fn case_variant_login_losing_user_creation_race_returns_409() {
    assert_raced_login_conflicts(false).await;
}

#[tokio::test]
async fn case_variant_login_losing_agent_creation_race_returns_409() {
    assert_raced_login_conflicts(true).await;
}
