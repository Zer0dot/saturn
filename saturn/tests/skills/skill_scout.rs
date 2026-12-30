//! Skill scout: `spawn_scout_fork` (marker, model binding, inherited history
//! and brief) and the receipts its curation tools leave on the parent.

use crate::common::{
    agent_row, create_test_agent, exec, say, scalar, test_pool, Tap, ToolResultExt,
};
use crate::support::{row, SkillRig};
use genai::chat::ChatRole;
use saturn::config::WorkspaceConfig;
use saturn::db::{self, Agent, AgentStatus};
use saturn::events::{EventBus, SystemEvent};
use saturn::interrupt::{self, InterruptCause, InterruptEntry};
use saturn::prefix::{notice, NoticeKind};
use saturn::skills::scout::{self, Review};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// Spawns a `review` scout of `parent` with workspace isolation off.
async fn spawn(pool: &SqlitePool, parent: &Agent, review: Review) -> Agent {
    let (events, _rx) = EventBus::channel(16);
    let workspace = WorkspaceConfig {
        enabled: false,
        ..Default::default()
    };
    let interrupts = Default::default();
    let id = scout::spawn_scout_fork(review, pool, &events, &interrupts, &workspace, parent, 60)
        .await
        .unwrap();
    agent_row(pool, &id).await
}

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
    let parent = create_test_agent(&pool, "researcher", None).await;
    for turn in ["did-a-thing", "did-another"] {
        say(&pool, &parent.id, ChatRole::Assistant, turn).await;
    }
    // A pre-existing skill so the brief's dedup list is non-empty.
    db::upsert_skill(&pool, &row("existing", "Already covered."))
        .await
        .unwrap();
    exec(&pool, "UPDATE agents SET skill_scout_model='some-scout-alias', skill_scout_reasoning_effort='low' WHERE id=?", &[&parent.id]).await;

    let fork = spawn(&pool, &parent, Review::Skill).await;

    assert!(
        fork.is_skill_scout,
        "scout fork must carry the scout marker"
    );
    let parent_id = fork.ephemeral_parent_id.as_deref();
    assert_eq!(parent_id, Some(parent.id.as_str()));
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

    let hist = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(hist.len(), 3, "2 inherited parent rows + 1 brief row");
    // The brief is appended after the inherited snapshot.
    assert_eq!(hist[2].role, ChatRole::User);
    let last = "FROM agent_history WHERE agent_id=? ORDER BY rowid DESC LIMIT 1";
    let label: String = scalar(&pool, &format!("SELECT from_label {last}"), &[&fork.id]).await;
    let message: Option<String> =
        scalar(&pool, &format!("SELECT message_id {last}"), &[&fork.id]).await;
    assert_eq!((label.as_str(), message), ("system", None));
    let brief = hist[2].content.first_text().unwrap();
    assert!(brief.contains("SKILL SCOUT"));
    assert!(
        brief.contains("existing — Already covered."),
        "brief must list existing skills for dedup"
    );

    // Promotion edits the runtime seed but not a human quoting it verbatim.
    db::append_history_message(&pool, &fork.id, &hist[2], None, Some("user:u1:Ada"))
        .await
        .unwrap();
    let promoted = db::materialize_persistent_fork(&pool, &Default::default(), &fork, "Continued")
        .await
        .unwrap();
    let rows = db::get_history_messages(&pool, &promoted.id).await.unwrap();
    assert!(!rows[2].content.is_empty());
    assert_ne!(rows[2].content.first_text(), hist[2].content.first_text());
    assert_eq!(rows[3].content.first_text(), hist[2].content.first_text());

    assert!(db::has_live_skill_scout(&pool, &parent.id).await.unwrap());
}

#[tokio::test]
async fn has_live_scout_clears_after_termination() {
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "p", None).await;
    let scout = spawn(&pool, &parent, Review::Skill).await;
    assert!(db::has_live_skill_scout(&pool, &parent.id).await.unwrap());

    // Termination frees the overlap slot; there is no release hook.
    db::transition_agent_status(&pool, &scout.id, AgentStatus::Idle, AgentStatus::Terminated)
        .await
        .unwrap();
    assert!(!db::has_live_skill_scout(&pool, &parent.id).await.unwrap());
}

#[tokio::test]
async fn scout_forks_track_current_chat_binding_and_independent_overrides() {
    /// `(model, model_tier, reasoning_effort)` of a spawned scout.
    type Binding = (
        Option<&'static str>,
        Option<&'static str>,
        Option<&'static str>,
    );
    /// Agent-row SQL and canvas settings, then the tool and skill bindings.
    type Step = (
        Option<&'static str>,
        &'static [(&'static str, &'static str)],
        Binding,
        Option<Binding>,
    );
    let pool = test_pool().await;
    let parent = create_test_agent(&pool, "p", None).await;
    let steps: [Step; 5] = [
        (
            Some("UPDATE agents SET model='astra', reasoning_effort='high', skill_scout_model='powerful', approval_scout_model='cheap' WHERE id=?"),
            &[],
            (Some("astra"), None, Some("high")),
            Some((None, Some("powerful"), Some("high"))),
        ),
        (
            Some("UPDATE agents SET model=NULL, model_tier='normal', skill_scout_model=NULL, tool_scout_model='opus', tool_scout_reasoning_effort='low' WHERE id=?"),
            &[],
            (Some("opus"), None, Some("low")),
            Some((None, Some("normal"), Some("high"))),
        ),
        (
            Some("UPDATE agents SET tool_scout_model=NULL, tool_scout_reasoning_effort=NULL WHERE id=?"),
            &[],
            (None, Some("normal"), Some("high")),
            None,
        ),
        (
            None,
            &[("tool_scout_model", "cheap"), ("skill_scout_model", "astra")],
            (None, Some("cheap"), Some("high")),
            Some((Some("astra"), None, Some("high"))),
        ),
        (
            Some("UPDATE agents SET tool_scout_model='@chat', skill_scout_model='cheap' WHERE id=?"),
            &[],
            (None, Some("normal"), Some("high")),
            Some((None, Some("cheap"), Some("high"))),
        ),
    ];
    for (step, (sql, settings, tool, skill)) in steps.into_iter().enumerate() {
        if let Some(sql) = sql {
            exec(&pool, sql, &[&parent.id]).await;
        }
        for (key, value) in settings {
            db::set_setting(&pool, key, value).await.unwrap();
        }
        let mut reviews = vec![(Review::Tool { pins: vec![] }, tool)];
        reviews.extend(skill.map(|binding| (Review::Skill, binding)));
        for (review, expected) in reviews {
            let fork = spawn(&pool, &parent, review).await;
            let got = (
                fork.model.as_deref(),
                fork.model_tier.as_deref(),
                fork.reasoning_effort.as_deref(),
            );
            assert_eq!(got, expected, "step {step}: (model, tier, effort)");
        }
    }
}

/// A live skill scout of the agent `curated`, plus a tool rig for both.
struct Harness {
    pool: SqlitePool,
    parent: Agent,
    scout: Agent,
    rig: SkillRig,
}

impl Harness {
    async fn new() -> Self {
        let pool = test_pool().await;
        let parent = create_test_agent(&pool, "curated", None).await;
        let rig = SkillRig::new(&pool, |config| {
            config.skills.scout.detach_min_age_secs = 3600;
            config.workspace.enabled = false;
        });
        let tools = &rig.tools;
        let id = scout::spawn_scout_fork(
            Review::Skill,
            &pool,
            &tools.events,
            tools.ctx("").interrupt_map,
            &tools.config.workspace,
            &parent,
            60,
        )
        .await
        .unwrap();
        let scout = agent_row(&pool, &id).await;
        Self {
            pool,
            parent,
            scout,
            rig,
        }
    }

    fn interrupts(&self) -> &saturn::InterruptMap {
        self.rig.tools.ctx("").interrupt_map
    }

    /// Runs `tool` as the scout.
    async fn scout(&self, tool: &str, args: Value) -> ToolResult {
        let ctx = ToolContext {
            ephemeral_parent_id: Some(&self.parent.id),
            is_skill_scout: true,
            ..self.rig.ctx(&self.scout.id)
        };
        execute_tool(&ctx, tool, &args).await
    }

    /// Runs `tool` as the parent itself.
    async fn parent(&self, tool: &str, args: Value) -> ToolResult {
        self.rig.run(&self.parent.id, tool, args).await
    }

    async fn seed(&self, name: &str) {
        db::upsert_skill(&self.pool, &row(name, "d")).await.unwrap();
    }

    async fn attached(&self, name: &str) -> Option<db::SkillAttachmentMeta> {
        db::get_skill_attachment(&self.pool, &self.parent.id, name)
            .await
            .unwrap()
    }

    /// Ages the attachment of `name` past the detach residency guard.
    async fn backdate(&self, name: &str) {
        let sql = "UPDATE agent_skills SET attached_at = 1 WHERE agent_id = ? AND skill_name = ?";
        exec(&self.pool, sql, &[&self.parent.id, name]).await;
    }

    /// The receipts in the parent's history, once those due to it are stored.
    async fn receipts(&self) -> Vec<String> {
        notice::deliver_to_idle(&self.pool, &self.rig.tools.events)
            .await
            .unwrap();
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

    async fn block_receipts(&self, block: bool) {
        let sql = if block {
            "CREATE TRIGGER reject_receipt BEFORE INSERT ON pending_notices BEGIN SELECT RAISE(ABORT, 'receipt blocked'); END"
        } else {
            "DROP TRIGGER reject_receipt"
        };
        exec(&self.pool, sql, &[]).await;
    }
}

fn hours_ago(hours: i64) -> String {
    (chrono::Utc::now().timestamp() - hours * 3600).to_string()
}

#[tokio::test]
async fn real_tool_receipts_undo_noops_and_callback_silence() {
    let h = Harness::new().await;
    let create = json!({
        "name": "release-notes", "description": "Write repeatable release notes.",
        "body": "First collect a diff.", "force": true
    });
    let created = h.scout("create_skill", create).await.ok();
    assert_eq!(created["status"], "created");
    assert_eq!(created["attached"], true);
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] created `release-notes`"]
    );
    let attached = h.attached("release-notes").await.unwrap();
    assert_eq!(attached.attached_by, "scout");

    let name = json!({"name": "release-notes"});
    let update = json!({"name": "release-notes", "body": "First collect the complete diff."});
    let detach = json!({
        "name": "release-notes", "rationale": "No longer relevant to recurring work"
    });
    for (tool, args, status) in [
        ("update_skill", name.clone(), "unchanged"),
        ("update_skill", update, "updated"),
        ("attach_skill", name.clone(), "already_attached"),
    ] {
        let result = h.scout(tool, args).await.ok();
        assert_eq!(result["status"], status, "{tool}");
    }
    h.backdate("release-notes").await;
    let detached = h.scout("detach_skill", detach).await.ok();
    assert_eq!(detached["status"], "detached");
    let attached = h.scout("attach_skill", name).await.ok();
    assert_eq!(attached["status"], "attached");
    let before = h.receipts().await;
    assert_eq!(
        before,
        [
            "[Skill scout] created `release-notes`",
            "[Skill scout] updated `release-notes`",
            "[Skill scout] detached `release-notes` — No longer relevant to recurring work",
            "[Skill scout] attached `release-notes`",
        ]
    );

    let ctx = h.rig.ctx(&h.scout.id);
    let answer = saturn::callback_answer::AnswerCtx {
        pool: &h.pool,
        events: ctx.events,
        workspace: ctx.workspace,
        interrupt_map: ctx.interrupt_map,
        sync_parked: ctx.sync_parked,
    };
    let callback = h.scout.spawn_callback_id.as_deref().unwrap();
    let reply = "I changed everything and nothing";
    saturn::callback_answer::answer_callback(&answer, &h.scout.id, callback, reply, None, None)
        .await
        .unwrap();
    assert_eq!(h.receipts().await, before);
    let detach = json!({"name": "release-notes", "rationale": "No longer relevant"});
    h.scout("detach_skill", detach).await.err();
    assert_eq!(h.receipts().await, before);
}

#[tokio::test]
async fn receipt_insert_failure_rolls_back_attachment_and_guards_pins() {
    let h = Harness::new().await;
    h.seed("pin").await;
    let pin = json!({"name": "pin"});
    let detach = json!({"name": "pin", "rationale": "Obsolete"});
    let attached = h.scout("attach_skill", pin.clone()).await.ok();
    assert_eq!(attached["status"], "attached");
    h.backdate("pin").await;
    let before = h.receipts().await;

    h.block_receipts(true).await;
    let error = h.scout("detach_skill", detach.clone()).await.err();
    assert!(error.contains("receipt blocked"), "detach: {error}");
    assert!(h.attached("pin").await.is_some());
    db::detach_skill(&h.pool, &h.parent.id, "pin")
        .await
        .unwrap();
    let error = h.scout("attach_skill", pin).await.err();
    assert!(error.contains("receipt blocked"), "attach: {error}");
    assert!(h.attached("pin").await.is_none());
    assert_eq!(h.receipts().await, before);

    h.block_receipts(false).await;
    db::attach_skill(&h.pool, &h.parent.id, "pin", db::AttachedBy::User, 1)
        .await
        .unwrap();
    h.scout("detach_skill", detach).await.err();
    assert_eq!(h.receipts().await, before);
}

#[tokio::test]
async fn standalone_attach_then_detach_keeps_both_receipts() {
    let h = Harness::new().await;
    h.seed("existing").await;
    let attach = json!({"name": "existing"});
    let attached = h.scout("attach_skill", attach).await.ok();
    assert_eq!(attached["status"], "attached");
    h.backdate("existing").await;
    let detach = json!({"name": "existing", "rationale": "No recurring need"});
    let detached = h.scout("detach_skill", detach).await.ok();
    assert_eq!(detached["status"], "detached");
    assert_eq!(
        h.receipts().await,
        [
            "[Skill scout] attached `existing`",
            "[Skill scout] detached `existing` — No recurring need",
        ]
    );
    assert!(h.attached("existing").await.is_none());
    let recent = db::list_recent_scout_detaches(&h.pool, &h.parent.id, 10)
        .await
        .unwrap();
    assert!(recent
        .iter()
        .any(|(name, rationale, _)| name == "existing" && rationale == "No recurring need"));
}

/// No tool shows the receipt it leaves, so none may store one either.
#[tokio::test]
async fn every_receipt_is_shown_live_behind_the_notices_that_waited() {
    let h = Harness::new().await;
    let status = "UPDATE agents SET status = ? WHERE id = ?";
    exec(&h.pool, status, &["executing", &h.parent.id]).await;
    let renamed = db::post_notice(&h.pool, &h.parent.id, NoticeKind::Identity, "renamed");
    assert!(renamed.await.unwrap().is_empty());
    exec(&h.pool, status, &["idle", &h.parent.id]).await;

    let mut tap = Tap::new(&h.rig.tools.events, &[&h.parent.id]);
    let mut due = vec!["renamed".to_string()];
    for (tool, args, receipt) in [
        (
            "create_skill",
            json!({"name": "pin", "description": "d", "body": "one", "force": true}),
            "created `pin`",
        ),
        (
            "update_skill",
            json!({"name": "pin", "body": "two"}),
            "updated `pin`",
        ),
        (
            "recommend_skill",
            json!({"name": "pin", "reason": "fits"}),
            "recommended `pin` — fits",
        ),
        (
            "detach_skill",
            json!({"name": "pin", "rationale": "stale"}),
            "detached `pin` — stale",
        ),
        ("attach_skill", json!({"name": "pin"}), "attached `pin`"),
    ] {
        h.backdate("pin").await;
        h.scout(tool, args).await.ok();
        assert!(tap.drain_history().is_empty(), "{tool}");
        h.receipts().await;
        due.push(format!("[Skill scout] {receipt}"));
        let shown = tap.drain_history().into_iter();
        let shown: Vec<_> = shown.map(|row| row["content"][0]["Text"].clone()).collect();
        assert_eq!(shown, due, "{tool}");
        due.clear();
    }
}

/// The next review must know of it, or it could attach the skill again.
#[tokio::test]
async fn a_detach_during_the_parents_turn_is_recent_before_its_receipt_is_stored() {
    let h = Harness::new().await;
    let executing = "UPDATE agents SET status = 'executing' WHERE id = ?";
    for name in ["first", "second"] {
        h.seed(name).await;
        h.scout("attach_skill", json!({ "name": name })).await.ok();
        h.backdate(name).await;
        let detach = json!({"name": name, "rationale": "stale"});
        h.scout("detach_skill", detach).await.ok();
        assert_eq!(
            h.receipts().await.len(),
            2,
            "{name}: a turn has not stored it"
        );
        exec(&h.pool, executing, &[&h.parent.id]).await;
    }
    let recent = db::list_recent_scout_detaches(&h.pool, &h.parent.id, 10);
    let recent = recent.await.unwrap();
    let names: Vec<_> = recent.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(names, ["second", "first"]);
}

#[tokio::test]
async fn failed_authoring_preserves_baseline_rollback_and_no_receipt() {
    let h = Harness::new().await;
    let skills = h.rig.skills.path();
    let args = json!({
        "name": "failure-case", "description": "Write a repeatable thing.", "body": "old",
        "force": true
    });
    h.block_receipts(true).await;
    h.scout("create_skill", args.clone()).await.err();
    assert!(db::get_skill(&h.pool, "failure-case")
        .await
        .unwrap()
        .is_none());
    assert!(!skills.join("failure-case").exists());
    h.block_receipts(false).await;

    h.scout("create_skill", args).await.ok();
    let old = saturn::skills::storage::read_skill_md(skills, "failure-case").unwrap();
    let receipts = h.receipts().await;
    h.block_receipts(true).await;
    let update = json!({"name": "failure-case", "body": "new"});
    h.scout("update_skill", update).await.err();
    let now = saturn::skills::storage::read_skill_md(skills, "failure-case").unwrap();
    assert_eq!(now, old);
    assert_eq!(h.receipts().await, receipts);
}

#[tokio::test]
async fn stopped_or_terminated_scout_cannot_commit_new_receipts() {
    let h = Harness::new().await;
    h.seed("existing").await;
    let (sender, _) = tokio::sync::watch::channel(None);
    let entry = InterruptEntry::from(sender);
    h.interrupts()
        .lock()
        .unwrap()
        .insert(h.scout.id.clone(), entry);
    interrupt::signal(h.interrupts(), &h.scout.id, InterruptCause::OperatorStop);
    assert!(db::scout_is_live(&h.pool, &h.scout.id, &h.parent.id)
        .await
        .unwrap());
    let attach = json!({"name": "existing"});
    let error = h.scout("attach_skill", attach.clone()).await.err();
    assert!(
        error.contains("stopped"),
        "a terminal signal blocks commit before callback failure: {error}"
    );

    let workspace = &h.rig.tools.config.workspace;
    let events = &h.rig.tools.events;
    saturn::lifecycle::stop_agent(&h.pool, events, workspace, h.interrupts(), &h.scout.id)
        .await
        .unwrap();
    h.scout("attach_skill", attach).await.err();
    assert!(h.attached("existing").await.is_none());
    assert!(h.receipts().await.is_empty());
    let create = json!({
        "name": "after-stop", "description": "Never publish after stop.", "body": "No",
        "force": true
    });
    h.scout("create_skill", create).await.err();
    assert!(!h.rig.skills.path().join("after-stop").exists());
}

#[tokio::test]
async fn ordinary_tools_never_write_scout_receipts() {
    let h = Harness::new().await;
    let create = json!({
        "name": "ordinary", "description": "Ordinary authored skill.", "body": "first",
        "force": true
    });
    let name = json!({"name": "ordinary"});
    for (tool, args) in [
        ("create_skill", create),
        (
            "update_skill",
            json!({"name": "ordinary", "body": "second"}),
        ),
        ("detach_skill", name.clone()),
        ("attach_skill", name),
    ] {
        h.parent(tool, args).await.ok();
    }
    assert!(h.receipts().await.is_empty());
}

#[tokio::test]
async fn recent_use_and_residency_block_detach_but_old_use_is_not_immortal() {
    let h = Harness::new().await;
    h.seed("used").await;
    let now = chrono::Utc::now().timestamp();
    db::attach_skill(
        &h.pool,
        &h.parent.id,
        "used",
        db::AttachedBy::SelfAttached,
        now,
    )
    .await
    .unwrap();
    let request = json!({"name": "used", "rationale": "Historical task ended"});
    let error = h.scout("detach_skill", request.clone()).await.err();
    assert!(error.contains("too recent"), "{error}");

    let (old, recent) = (hours_ago(2), hours_ago(0));
    let sql = "UPDATE agent_skills SET attached_at = ?, last_used_at = ?, use_count = 3 WHERE agent_id = ? AND skill_name = 'used'";
    exec(&h.pool, sql, &[&old, &recent, &h.parent.id]).await;
    let error = h.scout("detach_skill", request.clone()).await.err();
    assert!(error.contains("used recently"), "{error}");
    assert!(h.receipts().await.is_empty());

    let sql = "UPDATE agent_skills SET last_used_at = ? WHERE agent_id = ? AND skill_name = 'used'";
    exec(&h.pool, sql, &[&old, &h.parent.id]).await;
    let detached = h.scout("detach_skill", request).await.ok();
    assert_eq!(detached["status"], "detached");
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] detached `used` — Historical task ended"]
    );
}

#[tokio::test]
async fn a_skill_the_agent_only_read_is_protected_from_detach() {
    let h = Harness::new().await;
    let create = json!({
        "name": "followed", "description": "Followed in the agent's own turn.",
        "body": "Do it.", "force": true
    });
    h.parent("create_skill", create).await.ok();
    h.backdate("followed").await;
    let name = json!({"name": "followed"});
    let request = json!({"name": "followed", "rationale": "Never used"});

    // The scout's own look at a skill is not a use of it.
    h.scout("read_skill", name.clone()).await.ok();
    let skill = db::get_skill(&h.pool, "followed").await.unwrap().unwrap();
    assert_eq!(skill.last_used_at, None);

    h.parent("read_skill", name).await.ok();
    let error = h.scout("detach_skill", request).await.err();
    assert!(error.contains("used recently"), "{error}");
    assert!(h.attached("followed").await.is_some());
}

#[tokio::test]
async fn recommendation_is_passive_and_does_not_pin_or_fabricate_missing_skills() {
    let h = Harness::new().await;
    let name = "verify-changes";
    let args = json!({"name": name, "reason": "Use for this audit."});
    h.scout("recommend_skill", args.clone()).await.err();
    let create = json!({
        "name": name, "description": "Verify a one-off change.",
        "body": "Inspect the affected surface."
    });
    h.parent("create_skill", create).await.ok();
    db::detach_skill(&h.pool, &h.parent.id, name).await.unwrap();
    let mut tap = Tap::new(&h.rig.tools.events, &[&h.parent.id]);
    let recommended = h.scout("recommend_skill", args.clone()).await.ok();
    assert_eq!(recommended["status"], "recommended");
    assert!(h.attached(name).await.is_none());
    assert_eq!(
        h.receipts().await,
        ["[Skill scout] recommended `verify-changes` — Use for this audit."]
    );
    let event = tap.next().await;
    assert_eq!(event["type"], "agent_history_updated");
    assert_eq!(event["agent_id"], h.parent.id);
    h.parent("recommend_skill", args).await.err();
}
