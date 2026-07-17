//! Skill scout — activity-gated ephemeral fork that authors skills for its
//! parent agent. Tool-dispatch carve-out and fire-counter logic are tested
//! elsewhere (`tools::mod`, `skills::scout`); this exercises DB-level
//! fork-spawn building blocks via the real `spawn_scout_fork` path.

use saturn::db::{self, AgentStatus};
use saturn::events::SystemEvent;
use saturn::skills::scout;
use tokio::sync::broadcast;

use crate::common::test_pool;

#[test]
fn skill_scout_ran_event_name() {
    let ev = SystemEvent::SkillScoutRan {
        agent_id: "a".into(),
    };
    assert_eq!(ev.event_name(), "skill_scout.ran");
}

#[tokio::test]
async fn spawn_creates_marked_fork_inheriting_history_and_brief() {
    let pool = test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "researcher", None).await;
    // History for the scout to inherit.
    for t in ["did-a-thing", "did-another"] {
        let msg = genai::chat::ChatMessage {
            role: genai::chat::ChatRole::Assistant,
            content: genai::chat::MessageContent::from_text(t),
            options: None,
        };
        db::append_history_message(&pool, &parent.id, &msg, None, Some("self"))
            .await
            .unwrap();
    }
    // A pre-existing skill so the brief's dedup list is non-empty.
    let frontmatter = saturn::skills::models::Frontmatter {
        name: Some("existing".into()),
        description: Some("Already covered.".into()),
        ..Default::default()
    };
    let row = saturn::skills::index::skill_row_from_parts(
        "existing",
        &frontmatter,
        &saturn::skills::models::SaturnSidecar::default(),
        "existing",
        1,
    );
    db::upsert_skill(&pool, &row).await.unwrap();

    let (events, _rx) = broadcast::channel(16);
    let workspace = saturn::config::WorkspaceConfig {
        enabled: false,
        root: "data/workspace".into(),
        ..Default::default()
    };

    // Raw model alias must be stored verbatim on the fork so the dispatcher
    // resolves tier-or-alias at dispatch — must not be pre-resolved away.
    let scout_id = scout::spawn_scout_fork(
        &pool,
        &events,
        &crate::common::empty_interrupt_map(),
        &workspace,
        &parent,
        Some("some-scout-alias"),
        60,
    )
    .await
    .unwrap();

    let fork = db::get_agent(&pool, &scout_id).await.unwrap().unwrap();
    assert!(
        fork.is_skill_scout,
        "scout fork must carry the scout marker"
    );
    assert_eq!(
        fork.ephemeral_parent_id.as_deref(),
        Some(parent.id.as_str())
    );
    assert_eq!(
        fork.model.as_deref(),
        Some("some-scout-alias"),
        "scout model must be stored verbatim for dispatch-time resolution"
    );

    let hist = db::get_history_messages(&pool, &scout_id).await.unwrap();
    assert_eq!(hist.len(), 3, "2 inherited parent rows + 1 brief row");
    // The last row is the scout brief (appended after the inherited snapshot).
    let brief: String = hist
        .last()
        .unwrap()
        .content
        .parts()
        .iter()
        .filter_map(|p| match p {
            genai::chat::ContentPart::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(brief.contains("SKILL SCOUT"));
    assert!(
        brief.contains("existing — Already covered."),
        "brief must list existing skills for dedup"
    );

    // Overlap-skip sees it as live.
    assert!(db::has_live_skill_scout(&pool, &parent.id).await.unwrap());
}

#[tokio::test]
async fn has_live_scout_clears_after_termination() {
    let pool = test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "p", None).await;
    let (events, _rx) = broadcast::channel(16);
    let workspace = saturn::config::WorkspaceConfig {
        enabled: false,
        root: "data/workspace".into(),
        ..Default::default()
    };

    let scout_id = scout::spawn_scout_fork(
        &pool,
        &events,
        &crate::common::empty_interrupt_map(),
        &workspace,
        &parent,
        None,
        60,
    )
    .await
    .unwrap();
    assert!(db::has_live_skill_scout(&pool, &parent.id).await.unwrap());

    // Overlap-skip self-corrects — termination frees the slot, no release hook.
    db::transition_agent_status(&pool, &scout_id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    assert!(!db::has_live_skill_scout(&pool, &parent.id).await.unwrap());
}

#[tokio::test]
async fn per_agent_scout_model_override_reads_back() {
    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "a", None).await;
    assert_eq!(
        db::get_skill_scout_model(&pool, &agent.id).await.unwrap(),
        None
    );
    // Set the per-agent column directly (the resolution path reads it).
    sqlx::query("UPDATE agents SET skill_scout_model = ? WHERE id = ?")
        .bind("powerful")
        .bind(&agent.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        db::get_skill_scout_model(&pool, &agent.id)
            .await
            .unwrap()
            .as_deref(),
        Some("powerful")
    );
}
