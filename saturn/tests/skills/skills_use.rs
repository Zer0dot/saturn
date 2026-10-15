//! Skill invocation surface (use_skill / browse_skills / read_skill).
//!
//! Tools whose `exec()` needs a full `ToolContext` are exercised via their
//! DB-level building blocks + pure helpers instead. Pins the snapshot
//! invariant: `snapshot = None` inherits ZERO history (runs only its seeded
//! procedure); the caller's latest rowid inherits the caller's history too.

use genai::chat::{ChatMessage, ChatRole, MessageContent};
use saturn::db;
use saturn::skills::invoke;
use saturn::tools;

use crate::common::test_pool;

fn sys_msg(text: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(text),
        options: None,
    }
}

fn self_msg(text: &str) -> ChatMessage {
    ChatMessage {
        role: ChatRole::Assistant,
        content: MessageContent::from_text(text),
        options: None,
    }
}

#[tokio::test]
async fn exec_wires_missing_and_zero_match_input_gates() {
    // Pins that `use_skill::exec` calls the input gates — the helper unit
    // tests alone can't catch a dropped call site in exec.
    use saturn::config::Config;
    use saturn::credentials::CredentialKey;
    use saturn::mcp::{McpSpawnConfig, McpSupervisor};
    use saturn::skills::sync_wait;
    use saturn::tools::{execute_tool, ToolContext, ToolResult};
    use saturn::watcher::WatcherRuntime;
    use std::collections::HashMap;
    use tokio::sync::broadcast;

    let pool = test_pool().await;
    let tmp = tempfile::TempDir::new().unwrap();
    let fm = saturn::skills::models::Frontmatter {
        name: Some("write-memory".into()),
        description: Some("d".into()),
        ..Default::default()
    };
    let sidecar = saturn::skills::models::SaturnSidecar::default();
    saturn::skills::storage::write_skill(
        tmp.path(),
        "write-memory",
        &fm,
        "Write $title with $content",
        &sidecar,
        false,
    )
    .unwrap();
    let row = saturn::skills::index::skill_row_from_parts(
        "write-memory",
        &fm,
        &sidecar,
        "write-memory",
        1,
    );
    db::upsert_skill(&pool, &row).await.unwrap();

    let (tx, _rx) = broadcast::channel(64);
    let mut config = Config::default();
    config.skills.enabled = true;
    config.skills.dir = tmp.path().display().to_string();
    let resolved_tiers = config.resolve_tiers().unwrap();
    let sandbox = saturn::tools::sandbox::SandboxPolicy::default();
    let protected_paths = saturn::tools::protected::ProtectedPaths::default();
    let credential_key = CredentialKey::from_secret("test-credential-key-at-least-32-bytes!");
    let mcp = McpSupervisor::new(pool.clone(), McpSpawnConfig::default());
    let watcher_runtime = WatcherRuntime::new();
    let interrupt_map = saturn::InterruptMap::default();
    let sync_parked = sync_wait::new_parked();
    let injected_integrations = Vec::new();
    let mcp_namespace_map: HashMap<String, (String, String)> = HashMap::new();
    let ctx = ToolContext {
        pool: &pool,
        agent_id: "agent-1",
        config: &config.tools,
        workspace: &config.workspace,
        limits: &config.limits,
        skills: &config.skills,
        mcp_config: &config.mcp,
        api: &config.api,
        events: &tx,
        sandbox: &sandbox,
        protected_paths: &protected_paths,
        uploads_dir: "data/uploads",
        injected_integrations: &injected_integrations,
        resolved_tiers: &resolved_tiers,
        workspace_dir: None,
        shared_dir: None,
        github: None,
        github_config: &config.github,
        credential_key: &credential_key,
        mcp: &mcp,
        demos: Default::default(),
        mcp_namespace_map: &mcp_namespace_map,
        ephemeral_parent_id: None,
        is_skill_scout: false,
        interrupt_map: &interrupt_map,
        sync_parked: &sync_parked,
        watcher_runtime: &watcher_runtime,
    };

    let args = serde_json::json!({
        "name": "write-memory",
        "inputs": {"target_file": "f", "instruction": "i"}
    });
    match execute_tool(&ctx, "use_skill", &args).await {
        ToolResult::Error(e) => {
            assert!(e.contains("$title, $content"), "must list slots: {e}");
            assert!(e.contains("target_file"), "must list supplied keys: {e}");
        }
        _ => panic!("zero-match inputs must be rejected by exec"),
    }
    match execute_tool(
        &ctx,
        "use_skill",
        &serde_json::json!({"name": "write-memory"}),
    )
    .await
    {
        ToolResult::Error(e) => assert!(e.contains("requires inputs"), "got: {e}"),
        _ => panic!("missing inputs must be rejected by exec"),
    }

    // Desynced index: DB row claims a hint, SKILL.md is argless. The gate
    // must follow the file — no "requires inputs" from the stale row.
    let fm_disk = saturn::skills::models::Frontmatter {
        name: Some("desync".into()),
        description: Some("d".into()),
        ..Default::default()
    };
    saturn::skills::storage::write_skill(
        tmp.path(),
        "desync",
        &fm_disk,
        "Just tidy up.",
        &sidecar,
        false,
    )
    .unwrap();
    let mut fm_db = fm_disk.clone();
    fm_db.argument_hint = Some("[stale-hint]".into());
    let row = saturn::skills::index::skill_row_from_parts("desync", &fm_db, &sidecar, "desync", 1);
    db::upsert_skill(&pool, &row).await.unwrap();
    // Fork spawn may succeed or fail later; only the gate's verdict matters.
    if let ToolResult::Error(e) =
        execute_tool(&ctx, "use_skill", &serde_json::json!({"name": "desync"})).await
    {
        assert!(!e.contains("requires inputs"), "stale DB hint gated: {e}");
    }

    // read_skill must teach the same contract the gate enforces: the file's
    // hint (absent), not the stale DB row's.
    match execute_tool(&ctx, "read_skill", &serde_json::json!({"name": "desync"})).await {
        ToolResult::Success(v) => assert!(
            v["argument_hint"].is_null(),
            "read_skill must surface the file hint, got: {}",
            v["argument_hint"]
        ),
        ToolResult::Error(e) => panic!("read_skill failed: {e}"),
        _ => panic!("read_skill returned an unexpected variant"),
    }
}

#[test]
fn skill_tools_are_registered() {
    let names = tools::builtin_tool_names();
    for t in ["use_skill", "browse_skills", "read_skill"] {
        assert!(names.contains(&t), "{t} must be in builtin_tool_names()");
    }
    let defs = tools::get_tool_definitions();
    for t in ["use_skill", "browse_skills", "read_skill"] {
        assert!(
            defs.iter().any(|d| d.name.as_str() == t),
            "{t} must be in get_tool_definitions()"
        );
    }
}

#[test]
fn use_skill_blocked_for_forks_browse_and_read_allowed() {
    // Fork-of-fork prevention: a skill fork can't invoke another skill;
    // read-only discovery stays available so forks can still inspect.
    assert!(
        tools::is_ephemeral_disabled("use_skill"),
        "use_skill must be on the ephemeral deny-list (no fork-of-fork)"
    );
    assert!(
        !tools::is_ephemeral_disabled("browse_skills"),
        "browse_skills is read-only — must stay available to forks"
    );
    assert!(
        !tools::is_ephemeral_disabled("read_skill"),
        "read_skill is read-only — must stay available to forks"
    );
}

#[tokio::test]
async fn skill_fork_with_null_snapshot_has_no_inherited_history() {
    // snapshot=None invariant: fork of a caller with history must see ONLY
    // its seeded row — contextual mode only passes None when caller has none.
    let pool = test_pool().await;
    let caller = db::create_agent(&pool, "caller", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for t in ["turn-1", "turn-2", "turn-3"] {
        db::append_history_message(&pool, &caller.id, &self_msg(t), None, Some("self"))
            .await
            .unwrap();
    }

    let fork = db::create_ephemeral_agent(
        &pool,
        "release-notes (skill)",
        None,
        Some(&caller.id),
        None,
        None,
        None,
        None,
        &caller.id,
        None, // <- snapshot None: zero inherited history
    )
    .await
    .unwrap();

    // Seed the procedure as a system row, exactly as use_skill::setup_fork does.
    let seed = invoke::build_fork_seed("release-notes", "Step 1. Do the thing.", &[], None);
    db::append_history_message(&pool, &fork.id, &sys_msg(&seed), None, Some("system"))
        .await
        .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        1,
        "fork must see ONLY its seeded procedure row, not the caller's 3 turns"
    );
    assert_eq!(history[0].role, ChatRole::System);
    let caller_history = db::get_history_messages(&pool, &caller.id).await.unwrap();
    assert_eq!(caller_history.len(), 3);
}

#[tokio::test]
async fn contextual_skill_fork_inherits_caller_history_plus_seed() {
    // mode="contextual": snapshot=caller's latest rowid, so the fork inherits
    // caller history AND the seed — mirrors use_skill's contextual branch.
    let pool = test_pool().await;
    let caller = db::create_agent(&pool, "caller", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for t in ["turn-1", "turn-2", "turn-3"] {
        db::append_history_message(&pool, &caller.id, &self_msg(t), None, Some("self"))
            .await
            .unwrap();
    }

    let snapshot = db::get_latest_history_rowid(&pool, &caller.id)
        .await
        .unwrap();
    assert!(
        snapshot.is_some(),
        "caller has history, so snapshot must be Some"
    );

    let fork = db::create_ephemeral_agent(
        &pool,
        "summarize (skill)",
        None,
        Some(&caller.id),
        None,
        None,
        None,
        None,
        &caller.id,
        snapshot, // <- inherit caller history up to here
    )
    .await
    .unwrap();
    let seed = invoke::build_fork_seed("summarize", "Summarize the conversation above.", &[], None);
    db::append_history_message(&pool, &fork.id, &sys_msg(&seed), None, Some("system"))
        .await
        .unwrap();

    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(
        history.len(),
        4,
        "contextual fork must inherit the caller's 3 turns plus its seed row"
    );
    assert_eq!(
        history[3].role,
        ChatRole::System,
        "seed row sorts after inherited rows"
    );
    // Caller history still untouched.
    assert_eq!(
        db::get_history_messages(&pool, &caller.id)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn disable_model_invocation_skill_is_indexed_but_flagged() {
    // disable_model_invocation=true stays browseable/indexed but use_skill
    // must refuse it; refusal lives in use_skill::exec — this locks the DB flag.
    let pool = test_pool().await;
    let now = chrono::Utc::now().timestamp();
    let skill = db::Skill {
        name: "user-only".into(),
        description: "only humans".into(),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: "user-only".into(),
        disable_model_invocation: true,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: None,
        created_at: now,
        updated_at: now,
        last_used_at: None,
    };
    db::upsert_skill(&pool, &skill).await.unwrap();
    let got = db::get_skill(&pool, "user-only").await.unwrap().unwrap();
    assert!(got.disable_model_invocation);
}

#[tokio::test]
async fn browse_filter_matches_name_and_description() {
    // Locks the fuzzy-match contract browse_skills relies on (substring over
    // name+description+when_to_use) via DB list + the same lowercase predicate.
    let pool = test_pool().await;
    let now = chrono::Utc::now().timestamp();
    for (name, desc) in [
        ("release-notes", "Generate release notes from a diff"),
        ("bisect-flaky", "Find a flaky test via bisection"),
    ] {
        let s = db::Skill {
            name: name.into(),
            description: desc.into(),
            when_to_use: None,
            argument_hint: None,
            allowed_tools_json: None,
            source_dir: name.into(),
            disable_model_invocation: false,
            user_invocable: true,
            model: None,
            effort: None,
            created_by_agent_id: None,
            created_at: now,
            updated_at: now,
            last_used_at: None,
        };
        db::upsert_skill(&pool, &s).await.unwrap();
    }
    let all = db::list_skills(&pool).await.unwrap();
    assert_eq!(all.len(), 2);

    let q = "flaky";
    let matched: Vec<_> = all
        .iter()
        .filter(|s| {
            s.name.to_ascii_lowercase().contains(q)
                || s.description.to_ascii_lowercase().contains(q)
        })
        .collect();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].name, "bisect-flaky");
}

// require-inputs gate is tested at exec's call site (src/tools/use_skill.rs);
// its helpers are unit-tested in skills::invoke.

#[test]
fn effort_tier_mapping_reachable_from_public_api() {
    // effort→tier mapping is load-bearing for use_skill's model selection.
    assert_eq!(invoke::effort_to_tier(Some("low")), Some("cheap"));
    assert_eq!(invoke::effort_to_tier(Some("high")), Some("normal"));
    assert_eq!(invoke::effort_to_tier(Some("max")), Some("powerful"));
    assert_eq!(invoke::effort_to_tier(None), None);
}
