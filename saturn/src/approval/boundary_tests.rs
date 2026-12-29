use super::*;
use crate::events::EventBus;
use crate::test_support::{agent, pool};
use crate::tools::http_integration::communication_grants;
use serde_json::json;
use std::collections::BTreeSet;

/// Skipping the snapshot also skips user restrictions, so growing this set
/// widens what runs unjudged; shrinking it stalls agents without a judge.
const WITHOUT_AUTHORITY: [&str; 17] = [
    "read_file",
    "search_files",
    "read_upload",
    "ask_user",
    "search_agents",
    "list_pending_callbacks",
    "shell_read",
    "shell_list",
    "search_integrations",
    "list_http_integrations",
    "list_schedules",
    "list_watchers",
    "list_common_integrations",
    "get_timezone",
    "browse_skills",
    "read_skill",
    "browse_tools",
];

struct Fixture {
    pool: SqlitePool,
    events: EventBus,
    agent_id: String,
    protected: ProtectedPaths,
    judges: JudgeSource,
}

async fn fixture() -> Fixture {
    let pool = pool().await;
    let agent_id = agent(&pool, "caller").await.id;
    Fixture {
        pool,
        events: EventBus::channel(4).0,
        agent_id,
        protected: ProtectedPaths::default(),
        judges: JudgeSource::default(),
    }
}

impl Fixture {
    fn ctx<'a>(&'a self, workspace_dir: Option<&'a Path>) -> ApprovalCtx<'a> {
        ApprovalCtx {
            pool: &self.pool,
            events: &self.events,
            agent_id: &self.agent_id,
            parent_id: None,
            role: "",
            native_default: true,
            workspace_dir,
            shared_dir: None,
            uploads_dir: "",
            mount_dirs: &[],
            path_additions: &[],
            working_dir: None,
            protected_paths: &self.protected,
            judges: &self.judges,
            transcript: &[],
            mcp_tools: None,
        }
    }
}

#[test]
fn tools_that_skip_the_authority_snapshot_are_pinned() {
    let flagged: BTreeSet<&str> = crate::tools::builtin_tool_names()
        .iter()
        .copied()
        .filter(|name| crate::tools::spec(name).unwrap().safe_without_authority)
        .collect();
    assert_eq!(flagged, BTreeSet::from(WITHOUT_AUTHORITY));
}

#[test]
fn only_judge_blocks_carry_their_stage_label() {
    use DecisionSource::{Classifier, FailClosed};
    for (stage, jev_p, source, reason) in [
        (Stage::Jev, Some(0.951), Classifier, "[Jev 0.95] risky"),
        (Stage::Llm, Some(0.4), Classifier, "[LLM judge] risky"),
        (Stage::Llm, None, FailClosed, "risky"),
        (Stage::Jev, None, Classifier, "risky"),
    ] {
        let block = |reason: &str| Decision::Block {
            reason: reason.into(),
            source,
        };
        let judgment = cascade::Judgment {
            decision: block("risky"),
            stage: Some(stage),
            jev_p,
        };
        assert_eq!(
            stage_labeled(judgment).decision,
            block(reason),
            "{stage:?} {jev_p:?}"
        );
    }
}

#[test]
fn the_shell_log_evicts_the_oldest_start() {
    let mut log = ShellLog::default();
    log.start("a", "restarted", "old");
    log.find("a", "restarted").unwrap().writes.push("x".into());
    log.start("a", "oldest", "sh");
    log.start("a", "restarted", "new");
    for i in 0..SHELLS_KEPT - 1 {
        log.start("b", &i.to_string(), "sh");
    }
    assert!(log.find("a", "oldest").is_none());
    let restarted = log.find("a", "restarted").unwrap();
    assert_eq!(restarted.command, "new");
    assert!(restarted.writes.is_empty());
    assert!(log.find("a", "0").is_none());
}

#[tokio::test]
async fn an_unreadable_connector_consent_blocks_the_send() {
    let fx = fixture().await;
    let (sender, _) = communication_grants::fixture(&fx.pool, &fx.agent_id, "the_send").await;
    communication_grants::put(&fx.pool, &sender.id)
        .await
        .unwrap();
    let corrupted = sqlx::query("UPDATE settings SET value = '{' WHERE key LIKE '%' || ?")
        .bind(&sender.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_eq!(corrupted.rows_affected(), 1);
    let mut events = fx.events.subscribe();
    let args = json!({"chat_id": -100101, "text": "Received."});
    let (decision, scope) = decide_scoped(&fx.ctx(None), "the_send", &args, None).await;
    let blocked = fail_closed("Communication connector consent unavailable");
    assert_eq!(decision, blocked);
    assert!(scope.http.is_none());
    let row = recent_decisions(&fx.pool, 1).await.unwrap().remove(0);
    let SystemEvent::ToolBlocked {
        summary,
        decision_id,
        created_at,
        ..
    } = events.try_recv().unwrap()
    else {
        panic!("a block announces itself");
    };
    assert_eq!(summary, "Communication message (content withheld)");
    assert_eq!(
        (summary, decision_id, created_at),
        (row.summary, row.id, row.created_at)
    );
}

#[tokio::test]
async fn protected_patterns_block_a_brokered_send_by_rule() {
    let fx = fixture().await;
    communication_grants::fixture(&fx.pool, &fx.agent_id, "the_send").await;
    for body in [
        "A sample SSN is 000-00-0000.",
        "Private preview https://preview.example.invalid/demo?sig=fictional-signature-no-access",
        "Bank account number: 123456789",
    ] {
        let args = json!({"chat_id": -100101, "text": body});
        let gate = OwnedApproval::from_ctx(&fx.ctx(None));
        let decision = with_broker(gate, decide_brokered(&fx.pool, "the_send", &args)).await;
        let blocked = Decision::Block {
            reason: "Communication message contains a protected data pattern".into(),
            source: DecisionSource::Rule,
        };
        assert_eq!(decision, blocked, "{body}");
    }
}

#[tokio::test]
async fn drift_too_large_to_show_is_recorded_as_a_fail_closed_rule_block() {
    let fx = fixture().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("poll.sh"), "echo ok").unwrap();
    let key = "sh poll.sh";
    let args = json!({"name": "w", "poll_command": key});
    after_allow(&fx.ctx(Some(ws.path())), "create_watcher", &args).await;
    for i in 0..4 {
        std::fs::write(ws.path().join(format!("{i}.js")), "x".repeat(4_000)).unwrap();
    }
    let (judges, judge) = NeedleJudge::source("never");
    let launch = Launch {
        pool: &fx.pool,
        events: None,
        native: true,
        kind: LaunchKind::Watcher,
        owner: &fx.agent_id,
        key,
        base: Some(ws.path()),
        launcher: None,
        judges: Some(judges),
        protected: Some(Arc::new(ProtectedPaths::default())),
    };
    let refused = launch_drift(&launch).await.unwrap_err().reason;
    assert!(refused.contains("too many changes to judge"), "{refused}");
    assert_eq!(*judge.calls.lock().unwrap(), 0);
    let row = recent_decisions(&fx.pool, 1).await.unwrap().remove(0);
    assert_eq!(
        (row.decision.as_str(), row.stage.as_deref(), &*row.source),
        ("block", Some("rule"), "fail_closed")
    );
}
