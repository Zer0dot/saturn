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

    sqlx::query("UPDATE agents SET skill_scout_model='some-scout-alias', skill_scout_reasoning_effort='low' WHERE id=?")
        .bind(&parent.id).execute(&pool).await.unwrap();
    let scout_id = scout::spawn_scout_fork(
        scout::Review::Skill,
        &pool,
        &events,
        &crate::common::empty_interrupt_map(),
        &workspace,
        &parent,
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
    assert_eq!(
        fork.reasoning_effort.as_deref(),
        Some("low"),
        "scout effort must land on the fork row for dispatch"
    );

    let hist = db::get_history_messages(&pool, &scout_id).await.unwrap();
    assert_eq!(hist.len(), 3, "2 inherited parent rows + 1 brief row");
    // The last row is the scout brief (appended after the inherited snapshot).
    assert_eq!(hist.last().unwrap().role, genai::chat::ChatRole::User);
    let origin: (String, Option<String>) = sqlx::query_as(
        "SELECT from_label, message_id FROM agent_history WHERE agent_id=? ORDER BY rowid DESC LIMIT 1",
    ).bind(&scout_id).fetch_one(&pool).await.unwrap();
    assert_eq!(origin, ("system".into(), None));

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

    // Promotion edits the runtime seed but not a human quoting it verbatim.
    db::append_history_message(&pool, &scout_id, &hist[2], None, Some("user:u1:Ada"))
        .await
        .unwrap();
    let promoted = db::materialize_persistent_fork(&pool, &fork, "Continued")
        .await
        .unwrap();
    let rows = db::get_history_messages(&pool, &promoted.id).await.unwrap();
    assert!(!rows[2].content.is_empty());
    assert_ne!(rows[2].content.first_text(), hist[2].content.first_text());
    assert_eq!(rows[3].content.first_text(), hist[2].content.first_text());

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
        scout::Review::Skill,
        &pool,
        &events,
        &crate::common::empty_interrupt_map(),
        &workspace,
        &parent,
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
async fn scout_forks_track_current_chat_binding_and_independent_overrides() {
    let pool = test_pool().await;
    let parent = crate::common::create_test_agent(&pool, "p", None).await;
    let (events, _) = broadcast::channel(16);
    let spawn = async |review| {
        let id = scout::spawn_scout_fork(
            review,
            &pool,
            &events,
            &Default::default(),
            &saturn::config::WorkspaceConfig {
                enabled: false,
                ..Default::default()
            },
            &parent,
            60,
        )
        .await
        .unwrap();
        let fork = db::get_agent(&pool, &id).await.unwrap().unwrap();
        (fork.model, fork.model_tier, fork.reasoning_effort)
    };
    let tool = || scout::Review::Tool { pins: vec![] };
    sqlx::query("UPDATE agents SET model='astra', reasoning_effort='high', skill_scout_model='powerful', approval_scout_model='cheap' WHERE id=?").bind(&parent.id).execute(&pool).await.unwrap();
    assert_eq!(
        spawn(tool()).await,
        (Some("astra".into()), None, Some("high".into()))
    );
    assert_eq!(
        spawn(scout::Review::Skill).await,
        (None, Some("powerful".into()), Some("high".into()))
    );
    sqlx::query("UPDATE agents SET model=NULL, model_tier='normal', skill_scout_model=NULL, tool_scout_model='opus', tool_scout_reasoning_effort='low' WHERE id=?").bind(&parent.id).execute(&pool).await.unwrap();
    assert_eq!(
        spawn(tool()).await,
        (Some("opus".into()), None, Some("low".into()))
    );
    assert_eq!(
        spawn(scout::Review::Skill).await,
        (None, Some("normal".into()), Some("high".into()))
    );
    sqlx::query(
        "UPDATE agents SET tool_scout_model=NULL, tool_scout_reasoning_effort=NULL WHERE id=?",
    )
    .bind(&parent.id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        spawn(tool()).await,
        (None, Some("normal".into()), Some("high".into()))
    );
    db::set_setting(&pool, "tool_scout_model", "cheap")
        .await
        .unwrap();
    db::set_setting(&pool, "skill_scout_model", "astra")
        .await
        .unwrap();
    assert_eq!(
        spawn(tool()).await,
        (None, Some("cheap".into()), Some("high".into()))
    );
    assert_eq!(
        spawn(scout::Review::Skill).await,
        (Some("astra".into()), None, Some("high".into()))
    );
    sqlx::query("UPDATE agents SET tool_scout_model='@chat', skill_scout_model='cheap' WHERE id=?")
        .bind(&parent.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        spawn(tool()).await,
        (None, Some("normal".into()), Some("high".into()))
    );
    assert_eq!(
        spawn(scout::Review::Skill).await,
        (None, Some("cheap".into()), Some("high".into()))
    );
}

struct ReceiptHarness {
    pool: db::SqlitePool,
    parent: db::Agent,
    scout: db::Agent,
    config: saturn::Config,
    tiers: saturn::config::ResolvedTiers,
    events: broadcast::Sender<SystemEvent>,
    sandbox: saturn::tools::sandbox::SandboxPolicy,
    protected: saturn::tools::protected::ProtectedPaths,
    key: saturn::credentials::CredentialKey,
    mcp: saturn::mcp::McpSupervisor,
    watcher: saturn::watcher::WatcherRuntime,
    interrupts: saturn::InterruptMap,
    parked: saturn::skills::sync_wait::SyncParked,
    integrations: Vec<db::Integration>,
    namespaces: std::collections::HashMap<String, (String, String)>,
    skills_dir: tempfile::TempDir,
    workspace_dir: tempfile::TempDir,
    shared_dir: tempfile::TempDir,
}

impl ReceiptHarness {
    async fn new() -> Self {
        let pool = test_pool().await;
        let parent = crate::common::create_test_agent(&pool, "curated", None).await;
        let (events, _) = broadcast::channel(128);
        let workspace = saturn::config::WorkspaceConfig {
            enabled: false,
            ..Default::default()
        };
        let interrupts = saturn::InterruptMap::default();
        let scout_id = scout::spawn_scout_fork(
            scout::Review::Skill,
            &pool,
            &events,
            &interrupts,
            &workspace,
            &parent,
            60,
        )
        .await
        .unwrap();
        let scout = db::get_agent(&pool, &scout_id).await.unwrap().unwrap();
        let skills_dir = tempfile::TempDir::new().unwrap();
        let mut config = saturn::Config::default();
        config.skills.enabled = true;
        config.skills.dir = skills_dir.path().display().to_string();
        config.skills.scout.detach_min_age_secs = 3600;
        config.workspace = workspace;
        let tiers = config.resolve_tiers().unwrap();
        let mcp = saturn::mcp::McpSupervisor::new(pool.clone(), Default::default());
        Self {
            pool,
            parent,
            scout,
            config,
            tiers,
            events,
            sandbox: Default::default(),
            protected: Default::default(),
            key: saturn::credentials::CredentialKey::from_secret(
                "test-credential-key-at-least-32-bytes!",
            ),
            mcp,
            watcher: saturn::watcher::WatcherRuntime::new(),
            interrupts,
            parked: saturn::skills::sync_wait::new_parked(),
            integrations: Vec::new(),
            namespaces: Default::default(),
            skills_dir,
            workspace_dir: tempfile::TempDir::new().unwrap(),
            shared_dir: tempfile::TempDir::new().unwrap(),
        }
    }

    fn ctx(&self, scout: bool) -> saturn::tools::ToolContext<'_> {
        saturn::tools::ToolContext {
            pool: &self.pool,
            agent_id: if scout {
                &self.scout.id
            } else {
                &self.parent.id
            },
            config: &self.config.tools,
            workspace: &self.config.workspace,
            limits: &self.config.limits,
            skills: &self.config.skills,
            mcp_config: &self.config.mcp,
            api: &self.config.api,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected,
            uploads_dir: "data/uploads",
            injected_integrations: &self.integrations,
            resolved_tiers: &self.tiers,
            workspace_dir: Some(self.workspace_dir.path()),
            shared_dir: Some(self.shared_dir.path()),
            github: None,
            github_config: &self.config.github,
            credential_key: &self.key,
            mcp: &self.mcp,
            demos: Default::default(),
            mcp_namespace_map: &self.namespaces,
            ephemeral_parent_id: if scout { Some(&self.parent.id) } else { None },
            is_skill_scout: scout,
            interrupt_map: &self.interrupts,
            sync_parked: &self.parked,
            watcher_runtime: &self.watcher,
        }
    }

    async fn call(
        &self,
        scout: bool,
        tool: &str,
        args: serde_json::Value,
    ) -> saturn::tools::ToolResult {
        saturn::tools::execute_tool(&self.ctx(scout), tool, &args).await
    }

    async fn receipts(&self) -> Vec<String> {
        let history = db::get_history_messages(&self.pool, &self.parent.id)
            .await
            .unwrap();
        history
            .iter()
            .filter_map(|m| m.content.first_text())
            .filter(|text| text.starts_with("[Skill scout]"))
            .map(str::to_string)
            .collect()
    }
}

fn result_status(result: saturn::tools::ToolResult) -> serde_json::Value {
    match result {
        saturn::tools::ToolResult::Success(value) => value,
        saturn::tools::ToolResult::Error(error) => panic!("unexpected tool error: {error}"),
        _ => panic!("unexpected binary"),
    }
}

#[tokio::test]
async fn real_tool_receipts_undo_noops_and_callback_silence() {
    let h = ReceiptHarness::new().await;
    let create = result_status(
        h.call(
            true,
            "create_skill",
            serde_json::json!({
                "name": "release-notes", "description": "Write repeatable release notes.",
                "body": "First collect a diff.", "force": true
            }),
        )
        .await,
    );
    assert_eq!(create["status"], "created");
    assert_eq!(create["attached"], true);
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] created `release-notes`"]
    );
    assert_eq!(
        db::get_skill_attachment(&h.pool, &h.parent.id, "release-notes")
            .await
            .unwrap()
            .unwrap()
            .attached_by,
        "scout"
    );
    let no_change = result_status(
        h.call(
            true,
            "update_skill",
            serde_json::json!({"name": "release-notes"}),
        )
        .await,
    );
    assert_eq!(no_change["status"], "unchanged");
    assert_eq!(
        result_status(
            h.call(
                true,
                "update_skill",
                serde_json::json!({
                    "name": "release-notes", "body": "First collect the complete diff."
                })
            )
            .await
        )["status"],
        "updated"
    );
    assert_eq!(
        result_status(
            h.call(
                true,
                "attach_skill",
                serde_json::json!({"name": "release-notes"})
            )
            .await
        )["status"],
        "already_attached"
    );
    let old = chrono::Utc::now().timestamp() - 7200;
    sqlx::query("UPDATE agent_skills SET attached_at = ? WHERE agent_id = ? AND skill_name = ?")
        .bind(old)
        .bind(&h.parent.id)
        .bind("release-notes")
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        result_status(
            h.call(
                true,
                "detach_skill",
                serde_json::json!({
                    "name": "release-notes", "rationale": "No longer relevant to recurring work"
                })
            )
            .await
        )["status"],
        "detached"
    );
    assert_eq!(
        result_status(
            h.call(
                true,
                "attach_skill",
                serde_json::json!({"name": "release-notes"})
            )
            .await
        )["status"],
        "attached"
    );
    assert_eq!(
        h.receipts().await,
        [
            "[Skill scout] created `release-notes`",
            "[Skill scout] updated `release-notes`",
            "[Skill scout] detached `release-notes` — No longer relevant to recurring work",
            "[Skill scout] attached `release-notes`",
        ]
    );
    let before = h.receipts().await;
    let answer = saturn::callback_answer::AnswerCtx {
        pool: &h.pool,
        events: &h.events,
        workspace: &h.config.workspace,
        interrupt_map: &h.interrupts,
        sync_parked: &h.parked,
    };
    saturn::callback_answer::answer_callback(
        &answer,
        &h.scout.id,
        h.scout.spawn_callback_id.as_deref().unwrap(),
        "I changed everything and nothing",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(h.receipts().await, before);
    assert!(matches!(
        h.call(
            true,
            "detach_skill",
            serde_json::json!({
                "name": "release-notes", "rationale": "No longer relevant"
            })
        )
        .await,
        saturn::tools::ToolResult::Error(_)
    ));
    assert_eq!(h.receipts().await, before);
}

#[tokio::test]
async fn receipt_insert_failure_rolls_back_attachment_and_guards_pins() {
    let h = ReceiptHarness::new().await;
    let row = saturn::skills::index::skill_row_from_parts(
        "pin",
        &saturn::skills::models::Frontmatter {
            name: Some("pin".into()),
            description: Some("d".into()),
            ..Default::default()
        },
        &saturn::skills::models::SaturnSidecar::default(),
        "pin",
        1,
    );
    db::upsert_skill(&h.pool, &row).await.unwrap();
    assert_eq!(
        result_status(
            h.call(true, "attach_skill", serde_json::json!({"name": "pin"}))
                .await
        )["status"],
        "attached"
    );
    sqlx::query(
        "UPDATE agent_skills SET attached_at = 1 WHERE agent_id = ? AND skill_name = 'pin'",
    )
    .bind(&h.parent.id)
    .execute(&h.pool)
    .await
    .unwrap();
    let before = h.receipts().await;
    sqlx::query("CREATE TRIGGER reject_receipt BEFORE INSERT ON agent_history BEGIN SELECT RAISE(ABORT, 'receipt blocked'); END")
        .execute(&h.pool).await.unwrap();
    match h
        .call(
            true,
            "detach_skill",
            serde_json::json!({"name":"pin", "rationale":"Obsolete"}),
        )
        .await
    {
        saturn::tools::ToolResult::Error(error) => {
            assert!(error.contains("receipt blocked"), "{error}")
        }
        _ => panic!("receipt failure must refuse detach"),
    }
    assert!(db::get_skill_attachment(&h.pool, &h.parent.id, "pin")
        .await
        .unwrap()
        .is_some());
    db::detach_skill(&h.pool, &h.parent.id, "pin")
        .await
        .unwrap();
    match h
        .call(true, "attach_skill", serde_json::json!({"name":"pin"}))
        .await
    {
        saturn::tools::ToolResult::Error(error) => {
            assert!(error.contains("receipt blocked"), "{error}")
        }
        _ => panic!("receipt failure must refuse attach"),
    }
    assert!(db::get_skill_attachment(&h.pool, &h.parent.id, "pin")
        .await
        .unwrap()
        .is_none());
    assert_eq!(h.receipts().await, before);
    sqlx::query("DROP TRIGGER reject_receipt")
        .execute(&h.pool)
        .await
        .unwrap();
    db::attach_skill(&h.pool, &h.parent.id, "pin", db::AttachedBy::User, 1)
        .await
        .unwrap();
    assert!(matches!(
        h.call(
            true,
            "detach_skill",
            serde_json::json!({"name":"pin", "rationale":"Obsolete"})
        )
        .await,
        saturn::tools::ToolResult::Error(_)
    ));
    assert_eq!(h.receipts().await, before);
}

#[tokio::test]
async fn standalone_attach_then_detach_keeps_both_receipts() {
    let h = ReceiptHarness::new().await;
    let row = saturn::skills::index::skill_row_from_parts(
        "existing",
        &saturn::skills::models::Frontmatter {
            name: Some("existing".into()),
            description: Some("d".into()),
            ..Default::default()
        },
        &saturn::skills::models::SaturnSidecar::default(),
        "existing",
        1,
    );
    db::upsert_skill(&h.pool, &row).await.unwrap();
    assert_eq!(
        result_status(
            h.call(true, "attach_skill", serde_json::json!({"name":"existing"}))
                .await
        )["status"],
        "attached"
    );
    sqlx::query("UPDATE agent_skills SET attached_at = 1 WHERE agent_id = ?")
        .bind(&h.parent.id)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        result_status(
            h.call(
                true,
                "detach_skill",
                serde_json::json!({"name":"existing", "rationale":"No recurring need"})
            )
            .await
        )["status"],
        "detached"
    );
    assert_eq!(
        h.receipts().await,
        [
            "[Skill scout] attached `existing`",
            "[Skill scout] detached `existing` — No recurring need",
        ]
    );
    assert!(db::get_skill_attachment(&h.pool, &h.parent.id, "existing")
        .await
        .unwrap()
        .is_none());
    assert!(db::list_recent_scout_detaches(&h.pool, &h.parent.id, 10)
        .await
        .unwrap()
        .iter()
        .any(|(name, rationale, _)| name == "existing" && rationale == "No recurring need"));
}

#[tokio::test]
async fn failed_authoring_preserves_baseline_rollback_and_no_receipt() {
    let h = ReceiptHarness::new().await;
    sqlx::query("CREATE TRIGGER reject_receipt BEFORE INSERT ON agent_history BEGIN SELECT RAISE(ABORT, 'blocked'); END")
        .execute(&h.pool).await.unwrap();
    let args = serde_json::json!({
        "name":"failure-case", "description":"Write a repeatable thing.", "body":"old", "force":true
    });
    assert!(matches!(
        h.call(true, "create_skill", args.clone()).await,
        saturn::tools::ToolResult::Error(_)
    ));
    assert!(db::get_skill(&h.pool, "failure-case")
        .await
        .unwrap()
        .is_none());
    assert!(!h.skills_dir.path().join("failure-case").exists());
    sqlx::query("DROP TRIGGER reject_receipt")
        .execute(&h.pool)
        .await
        .unwrap();
    result_status(h.call(true, "create_skill", args).await);
    let old = saturn::skills::storage::read_skill_md(h.skills_dir.path(), "failure-case").unwrap();
    let receipts = h.receipts().await;
    sqlx::query("CREATE TRIGGER reject_receipt BEFORE INSERT ON agent_history BEGIN SELECT RAISE(ABORT, 'blocked'); END")
        .execute(&h.pool).await.unwrap();
    assert!(matches!(
        h.call(
            true,
            "update_skill",
            serde_json::json!({
                "name":"failure-case", "body":"new"
            })
        )
        .await,
        saturn::tools::ToolResult::Error(_)
    ));
    assert_eq!(
        saturn::skills::storage::read_skill_md(h.skills_dir.path(), "failure-case").unwrap(),
        old
    );
    assert_eq!(h.receipts().await, receipts);
}

#[tokio::test]
async fn stopped_or_terminated_scout_cannot_commit_new_receipts() {
    let h = ReceiptHarness::new().await;
    let row = saturn::skills::index::skill_row_from_parts(
        "existing",
        &saturn::skills::models::Frontmatter {
            name: Some("existing".into()),
            description: Some("d".into()),
            ..Default::default()
        },
        &saturn::skills::models::SaturnSidecar::default(),
        "existing",
        1,
    );
    db::upsert_skill(&h.pool, &row).await.unwrap();
    let (sender, _) = tokio::sync::watch::channel(None);
    h.interrupts.lock().unwrap().insert(
        h.scout.id.clone(),
        saturn::interrupt::InterruptEntry::from(sender),
    );
    saturn::interrupt::signal(
        &h.interrupts,
        &h.scout.id,
        saturn::interrupt::InterruptCause::OperatorStop,
    );
    assert!(db::scout_is_live(&h.pool, &h.scout.id, &h.parent.id)
        .await
        .unwrap());
    match h
        .call(true, "attach_skill", serde_json::json!({"name":"existing"}))
        .await
    {
        saturn::tools::ToolResult::Error(error) => assert!(error.contains("stopped"), "{error}"),
        _ => panic!("terminal signal must block commit before callback failure"),
    }
    saturn::lifecycle::stop_agent(
        &h.pool,
        &h.events,
        &h.config.workspace,
        &h.interrupts,
        &h.scout.id,
    )
    .await
    .unwrap();
    assert!(matches!(
        h.call(true, "attach_skill", serde_json::json!({"name":"existing"}))
            .await,
        saturn::tools::ToolResult::Error(_)
    ));
    assert!(db::get_skill_attachment(&h.pool, &h.parent.id, "existing")
        .await
        .unwrap()
        .is_none());
    assert!(h.receipts().await.is_empty());
    assert!(matches!(h.call(true, "create_skill", serde_json::json!({
        "name":"after-stop", "description":"Never publish after stop.", "body":"No", "force":true
    })).await, saturn::tools::ToolResult::Error(_)));
    assert!(!h.skills_dir.path().join("after-stop").exists());
}

#[tokio::test]
async fn ordinary_tools_never_write_scout_receipts() {
    let h = ReceiptHarness::new().await;
    result_status(h.call(false, "create_skill", serde_json::json!({
        "name":"ordinary", "description":"Ordinary authored skill.", "body":"first", "force":true
    })).await);
    result_status(
        h.call(
            false,
            "update_skill",
            serde_json::json!({"name":"ordinary", "body":"second"}),
        )
        .await,
    );
    result_status(
        h.call(
            false,
            "detach_skill",
            serde_json::json!({"name":"ordinary"}),
        )
        .await,
    );
    result_status(
        h.call(
            false,
            "attach_skill",
            serde_json::json!({"name":"ordinary"}),
        )
        .await,
    );
    assert!(h.receipts().await.is_empty());
}

#[tokio::test]
async fn recent_use_and_residency_block_detach_but_old_use_is_not_immortal() {
    let h = ReceiptHarness::new().await;
    let row = saturn::skills::index::skill_row_from_parts(
        "used",
        &saturn::skills::models::Frontmatter {
            name: Some("used".into()),
            description: Some("d".into()),
            ..Default::default()
        },
        &saturn::skills::models::SaturnSidecar::default(),
        "used",
        1,
    );
    db::upsert_skill(&h.pool, &row).await.unwrap();
    db::attach_skill(
        &h.pool,
        &h.parent.id,
        "used",
        db::AttachedBy::SelfAttached,
        chrono::Utc::now().timestamp(),
    )
    .await
    .unwrap();
    let request = serde_json::json!({"name":"used", "rationale":"Historical task ended"});
    assert!(
        matches!(h.call(true, "detach_skill", request.clone()).await, saturn::tools::ToolResult::Error(e) if e.contains("too recent"))
    );
    let old = chrono::Utc::now().timestamp() - 7200;
    sqlx::query("UPDATE agent_skills SET attached_at = ?, last_used_at = ?, use_count = 3 WHERE agent_id = ? AND skill_name = 'used'")
        .bind(old).bind(chrono::Utc::now().timestamp()).bind(&h.parent.id).execute(&h.pool).await.unwrap();
    assert!(
        matches!(h.call(true, "detach_skill", request.clone()).await, saturn::tools::ToolResult::Error(e) if e.contains("used recently"))
    );
    assert!(h.receipts().await.is_empty());
    sqlx::query(
        "UPDATE agent_skills SET last_used_at = ? WHERE agent_id = ? AND skill_name = 'used'",
    )
    .bind(old)
    .bind(&h.parent.id)
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(
        result_status(h.call(true, "detach_skill", request).await)["status"],
        "detached"
    );
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] detached `used` — Historical task ended"]
    );
}

#[tokio::test]
async fn recommendation_is_passive_and_does_not_pin_or_fabricate_missing_skills() {
    use saturn::tools::ToolResult;
    use serde_json::json;
    let h = ReceiptHarness::new().await;
    let name = "verify-changes";
    let args = json!({"name":name,"reason":"Use for this audit."});
    assert!(matches!(
        h.call(true, "recommend_skill", args.clone()).await,
        ToolResult::Error(_)
    ));
    result_status(h.call(false,"create_skill", json!({"name":name,"description":"Verify a one-off change.","body":"Inspect the affected surface."})).await);
    db::detach_skill(&h.pool, &h.parent.id, name).await.unwrap();
    let mut rx = h.events.subscribe();
    assert_eq!(
        result_status(h.call(true, "recommend_skill", args.clone()).await)["status"],
        "recommended"
    );
    assert!(
        matches!(rx.recv().await.unwrap(), SystemEvent::AgentHistoryUpdated { agent_id, .. } if agent_id == h.parent.id)
    );
    assert!(db::get_skill_attachment(&h.pool, &h.parent.id, name)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] recommended `verify-changes` — Use for this audit."]
    );
    assert!(matches!(
        h.call(false, "recommend_skill", args).await,
        ToolResult::Error(_)
    ));
}
