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
