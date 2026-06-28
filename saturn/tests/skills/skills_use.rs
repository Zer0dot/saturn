//! Phase 2 — skill invocation surface (use_skill / browse_skills / read_skill).
//!
//! Per the established convention (see `tools_create_schedule.rs`), tools whose
//! `exec()` needs a full `ToolContext` are exercised via their DB-level
//! building blocks + pure helpers rather than by constructing the heavy
//! context. The load-bearing snapshot invariant — a fork created with
//! `snapshot = None` inherits ZERO history and runs only on its seeded
//! procedure, while a fork created with the caller's latest rowid inherits the
//! caller's history — is locked directly at the DB layer here. Pure helpers
//! (render/effort/seed/section) are unit-tested in their modules.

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
    // Fork-of-fork prevention: a skill-execution fork must not invoke another
    // skill. Read-only discovery stays available so forks can still inspect.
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
    // The snapshot=None DB invariant. A caller with a rich history forks for
    // skill execution with snapshot=None; the fork must see ONLY its seeded
    // procedure row, none of the caller's history. (Contextual mode passes
    // None only when the caller has no history yet.)
    let pool = test_pool().await;
    let caller = db::create_agent(&pool, "caller", None, None, None, None, None, None, false)
        .await
        .unwrap();
    // Caller accumulates history.
    for t in ["turn-1", "turn-2", "turn-3"] {
        db::append_history_message(&pool, &caller.id, &self_msg(t), None, Some("self"))
            .await
            .unwrap();
    }

    // snapshot = None path: create_ephemeral_agent with no inherited rows.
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
    // And the caller's history is untouched.
    let caller_history = db::get_history_messages(&pool, &caller.id).await.unwrap();
    assert_eq!(caller_history.len(), 3);
}

#[tokio::test]
async fn contextual_skill_fork_inherits_caller_history_plus_seed() {
    // mode="contextual": the fork is created with snapshot = caller's latest
    // rowid, so it inherits the caller's history AND the seeded procedure.
    // This is the "operate on what I've been doing" path. Mirrors use_skill's
    // contextual branch at the DB layer.
    let pool = test_pool().await;
    let caller = db::create_agent(&pool, "caller", None, None, None, None, None, None, false)
        .await
        .unwrap();
    for t in ["turn-1", "turn-2", "turn-3"] {
        db::append_history_message(&pool, &caller.id, &self_msg(t), None, Some("self"))
            .await
            .unwrap();
    }

    // Contextual snapshot = caller's current latest rowid.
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
    // 3 inherited caller turns + 1 seeded procedure row.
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
    // A skill with disable-model-invocation=true is still browseable/indexed,
    // but use_skill must refuse it. We lock the DB-level flag here; the refusal
    // path lives in use_skill::exec (guarded by skill.disable_model_invocation).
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
    };
    db::upsert_skill(&pool, &skill).await.unwrap();
    let got = db::get_skill(&pool, "user-only").await.unwrap().unwrap();
    assert!(got.disable_model_invocation);
}

#[tokio::test]
async fn browse_filter_matches_name_and_description() {
    // Locks the fuzzy-match contract browse_skills relies on (substring over
    // name + description + when_to_use). We exercise the DB list + the same
    // lowercase-substring predicate browse uses.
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

// The require-inputs gate's truth table is now observed at exec's actual call
// site by `require_inputs_gate_rejects_only_args_skill_without_inputs` in
// `src/tools/use_skill.rs` (which drives the same `require_inputs_conflict`
// helper exec runs). The underlying `skill_takes_args` / `inputs_are_empty` /
// `missing_inputs_error` helpers are unit-tested in `skills::invoke`.

#[test]
fn effort_tier_mapping_reachable_from_public_api() {
    // The effort→tier mapping is load-bearing for use_skill's model selection;
    // confirm it's reachable + correct through the public module path.
    assert_eq!(invoke::effort_to_tier(Some("low")), Some("cheap"));
    assert_eq!(invoke::effort_to_tier(Some("high")), Some("normal"));
    assert_eq!(invoke::effort_to_tier(Some("max")), Some("powerful"));
    assert_eq!(invoke::effort_to_tier(None), None);
}
