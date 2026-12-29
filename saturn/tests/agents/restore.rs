//! Tests for `POST /agents/{id}/restore` — terminated persistent agent → idle.
//!
//! Restore flips `terminated` → `idle`, keeps id + history, re-admits to the
//! dispatcher. Ephemeral forks are never revivable, non-terminated agents can't
//! restore, and a name now held by a live agent receives a free numbered suffix.

use axum::http::{Method, StatusCode};
use genai::chat::{ChatMessage, ChatRole};
use saturn::config::Config;
use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, fork, say,
    test_app_with_config, test_app_with_events, test_config, Api, Reply,
};
use crate::support::{history, inbox_len};

async fn restore(api: &Api, agent_id: &str) -> Reply {
    let uri = format!("/api/v1/agents/{agent_id}/restore");
    api.call(Method::POST, &uri, None).await
}

/// An app whose workspaces live under `tmp`, logged in as `user`.
async fn workspace_app(tmp: &tempfile::TempDir, user: &str) -> (Api, SqlitePool) {
    let mut cfg = test_config();
    cfg.workspace.enabled = true;
    cfg.workspace.root = tmp.path().display().to_string();
    let (app, pool) = test_app_with_config(cfg).await;
    (Api::login(&app, user).await, pool)
}

#[tokio::test]
async fn restore_revives_a_terminated_agent_with_its_history_and_an_empty_inbox() {
    let (api, pool) = Api::authed().await;
    let agent = db::create_agent(
        &pool,
        db::NewAgent {
            idle_timeout_secs: Some(1),
            ..db::NewAgent::new("phoenix")
        },
    )
    .await
    .unwrap();
    say(
        &pool,
        &agent.id,
        ChatRole::User,
        "a message from a past life",
    )
    .await;
    create_test_message(&pool, &agent.id, "queued before death").await;
    create_test_message(&pool, &agent.id, "also queued").await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    assert_eq!(
        inbox_len(&pool, &agent.id).await,
        2,
        "precondition: two messages queued before restore"
    );
    exec(
        &pool,
        "UPDATE agents SET last_activity = 0 WHERE id = ?",
        &[&agent.id],
    )
    .await;
    // Lower bound captured pre-call: tighter than `> 0`, which any write passes.
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    assert_eq!(restore(&api, &agent.id).await.ok()["restored"], true);

    let row = agent_row(&pool, &agent.id).await;
    assert_eq!(row.status, AgentStatus::Idle, "restore must flip to idle");
    assert_eq!(row.id, agent.id, "id is preserved across restore");
    assert_eq!(
        row.idle_timeout_secs,
        Some(0),
        "restore clears the idle timeout so the agent isn't auto-reaped again"
    );
    // Without the bump, idle-timeout auto-terminate reaps it immediately.
    assert!(
        row.last_activity >= before,
        "restore must bump last_activity to ~now (>= {before}), got {}",
        row.last_activity
    );
    assert_eq!(
        history(&pool, &agent.id).await.len(),
        1,
        "conversation history survives a terminate + restore round-trip"
    );
    // Leftover inbox rows would re-dispatch it: list_ready_agents keys off them.
    assert_eq!(
        inbox_len(&pool, &agent.id).await,
        0,
        "restore must drain the pre-death inbox"
    );
    let ready = db::list_ready_agents(&pool).await.unwrap();
    assert!(
        !ready.iter().any(|r| r.agent.id == agent.id),
        "a restored agent with a drained inbox must not be dispatch-ready"
    );

    // "Later": the restored agent has sat idle well past its old timeout.
    exec(
        &pool,
        "UPDATE agents SET last_activity = 0 WHERE id = ?",
        &[&agent.id],
    )
    .await;
    let due = db::list_agents_for_termination(&pool, 300).await.unwrap();
    assert!(
        !due.iter().any(|a| a.id == agent.id),
        "a manually-restored agent must not be auto-terminated again"
    );
}

#[derive(Debug)]
enum Target {
    Alive,
    Missing,
    TerminatedFork,
}

#[tokio::test]
async fn restore_rejects_live_missing_and_ephemeral_agents() {
    for (seed, status, code) in [
        (Target::Alive, StatusCode::CONFLICT, Some("not_terminated")),
        (Target::Missing, StatusCode::NOT_FOUND, None),
        (
            Target::TerminatedFork,
            StatusCode::CONFLICT,
            Some("not_revivable"),
        ),
    ] {
        let (api, pool) = Api::authed().await;
        let parent = create_test_agent(&pool, "parent", None).await;
        let id = match seed {
            Target::Alive => parent.id,
            Target::Missing => "no-such-id".to_string(),
            Target::TerminatedFork => {
                let fork = fork(&pool, "parent", &parent, None).await;
                db::force_terminate_agent(&pool, &fork.id).await.unwrap();
                fork.id
            }
        };

        let reply = restore(&api, &id).await;
        assert_eq!(reply.status, status, "{seed:?}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{seed:?}");
        }
    }
}

#[tokio::test]
async fn restore_renames_collision_without_mixing_replacement_history() {
    let (api, pool) = Api::authed().await;
    let dead = create_test_agent(&pool, "bob", None).await;
    db::append_history_message(
        &pool,
        &dead.id,
        &ChatMessage::user("old history"),
        None,
        None,
    )
    .await
    .unwrap();
    let terminate = format!("/api/v1/agents/{}/terminate", dead.id);
    api.call(Method::POST, &terminate, None).await.ok();
    let replacement = api
        .post("/api/v1/agents", json!({"title":"bob"}))
        .await
        .is(StatusCode::CREATED);
    let replacement_id = replacement["id"].as_str().unwrap();
    assert_ne!(replacement_id, dead.id);
    let new_history = ChatMessage::user("new history");
    db::append_history_message(&pool, replacement_id, &new_history, None, None)
        .await
        .unwrap();

    restore(&api, &dead.id).await.ok();
    let restored = agent_row(&pool, &dead.id).await;
    assert_eq!(restored.title, "bob (1)");
    assert_eq!(restored.status, AgentStatus::Idle);
    assert_eq!(agent_row(&pool, replacement_id).await.title, "bob");
    let old = history(&pool, &dead.id).await;
    let new = history(&pool, replacement_id).await;
    assert_eq!(old.len(), 2, "its own row, then the notice of its new name");
    let notice = serde_json::to_string(&old[1]).unwrap();
    assert!(notice.contains("restored as") && notice.contains("bob (1)"));
    assert_eq!(new.len(), 1);
    assert!(serde_json::to_string(&old).unwrap().contains("old history"));
    assert!(!serde_json::to_string(&old).unwrap().contains("new history"));
    assert!(serde_json::to_string(&new).unwrap().contains("new history"));
    assert!(!serde_json::to_string(&new).unwrap().contains("old history"));
}

#[tokio::test]
async fn restore_skips_occupied_numbered_suffix_and_emits_committed_title() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "operator").await;
    let dead = create_test_agent(&pool, "bob", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();
    let replacement = create_test_agent(&pool, "Bob", None).await;
    let suffix = create_test_agent(&pool, "BOB (1)", None).await;
    let mut receiver = events.subscribe();

    restore(&api, &dead.id).await.ok();
    assert_eq!(agent_row(&pool, &dead.id).await.title, "bob (2)");
    assert_eq!(agent_row(&pool, &replacement.id).await.title, "Bob");
    assert_eq!(agent_row(&pool, &suffix.id).await.title, "BOB (1)");
    let restored: Vec<(String, String)> = drain(&mut receiver)
        .into_iter()
        .filter_map(|event| match event {
            SystemEvent::AgentRestored { id, title, .. } => Some((id, title)),
            _ => None,
        })
        .collect();
    assert!(!restored.is_empty());
    for (id, title) in restored {
        assert_eq!(id, dead.id);
        assert_eq!(title, "bob (2)");
    }
}

#[tokio::test]
async fn restore_emits_agent_restored_event() {
    let (app, pool, events) = test_app_with_events().await;
    let api = Api::login(&app, "test_user").await;
    let agent = create_test_agent(&pool, "comeback", Some("scout")).await;
    let sql = "UPDATE agents SET avatar_path = ? WHERE id = ?";
    exec(&pool, sql, &["data/uploads/face.png", &agent.id]).await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    let mut rx = events.subscribe();

    restore(&api, &agent.id).await.ok();

    let evt = rx.try_recv().expect("an event must be emitted on restore");
    match evt {
        SystemEvent::AgentRestored {
            id,
            title,
            role,
            avatar_path,
        } => {
            assert_eq!(id, agent.id);
            assert_eq!(title, "comeback");
            assert_eq!(role.as_deref(), Some("scout"));
            // Fresh clients re-add the node from this event alone.
            assert_eq!(avatar_path.as_deref(), Some("data/uploads/face.png"));
        }
        other => panic!("expected AgentRestored, got {other:?}"),
    }
    // Paired AgentStatusChanged{idle} follows for liveness-only consumers.
    let evt = rx
        .try_recv()
        .expect("a status_changed event must follow AgentRestored");
    match evt {
        SystemEvent::AgentStatusChanged { id, status } => {
            assert_eq!(id, agent.id);
            assert_eq!(status, "idle");
        }
        other => panic!("expected AgentStatusChanged, got {other:?}"),
    }
}

#[tokio::test]
async fn restore_rejects_when_agent_cap_reached() {
    let mut cfg = Config::default();
    cfg.limits.enabled = true;
    cfg.limits.max_persistent_agents = 1;
    let (app, pool) = test_app_with_config(cfg).await;
    let api = Api::login(&app, "test_user").await;
    // Restore re-admits a persistent agent, so a full cap 429s it like spawn.
    // Live agent fills the cap; terminated agents don't count toward it.
    create_test_agent(&pool, "incumbent", None).await;
    let dead = create_test_agent(&pool, "challenger", None).await;
    db::force_terminate_agent(&pool, &dead.id).await.unwrap();

    restore(&api, &dead.id)
        .await
        .code(StatusCode::TOO_MANY_REQUESTS, "agent_cap_reached");
    assert_eq!(
        agent_row(&pool, &dead.id).await.status,
        AgentStatus::Terminated
    );
}

#[tokio::test]
async fn restore_clears_leftover_private_files_before_reopening_workspace() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (api, pool) = workspace_app(&tmp, "workspace_restore").await;
    let agent = create_test_agent(&pool, "private-restore", None).await;
    let dir = tmp.path().join("agents").join(&agent.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("private-before-death"), "old secret").unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    restore(&api, &agent.id).await.ok();
    assert!(!dir.join("private-before-death").exists());
    assert!(dir.is_dir());
    std::fs::write(dir.join("new-session"), "usable").unwrap();
    assert_eq!(agent_row(&pool, &agent.id).await.status, AgentStatus::Idle);
}

#[cfg(unix)]
#[tokio::test]
async fn restore_refuses_stale_symlink_instead_of_exposing_external_data() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (api, pool) = workspace_app(&tmp, "symlink_restore").await;
    let agent = create_test_agent(&pool, "symlink-restore", None).await;
    let dir = tmp.path().join("agents").join(&agent.id);
    let outside = tmp.path().join("other-data");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("retained"), "safe").unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();

    restore(&api, &agent.id)
        .await
        .is(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        agent_row(&pool, &agent.id).await.status,
        AgentStatus::Terminated
    );
    assert!(outside.join("retained").exists());
}

/// The runtime of this test has one thread, which a removal must not hold; one
/// whose request is dropped keeps the lock until it is through.
#[tokio::test]
async fn restore_removes_the_old_workspace_off_the_async_worker() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (api, pool) = workspace_app(&tmp, "u").await;
    let agent = create_test_agent(&pool, "phoenix", None).await;
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    let dir = tmp.path().join("agents").join(&agent.id);
    for is_dropped in [true, false] {
        std::fs::create_dir_all(&dir).unwrap();
        for n in 0..20_000 {
            std::fs::write(dir.join(format!("{n:05}")), "").unwrap();
        }
        let mut restored = Box::pin(restore(&api, &agent.id));
        let mut seen_halfway = false;
        let reply = loop {
            tokio::select! {
                biased;
                reply = &mut restored => break Some(reply),
                _ = tokio::task::yield_now() => {}
            }
            seen_halfway |= !dir.join("00000").exists() && dir.join("19999").exists();
            if seen_halfway && is_dropped {
                break None;
            }
        };
        assert!(seen_halfway);
        drop(restored);
        let _guard = saturn::workspace::lock_agent_workspace(&agent.id).await;
        match reply {
            Some(reply) => {
                assert_eq!(reply.ok()["restored"], true);
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            }
            None => assert!(!dir.exists()),
        }
    }
}
