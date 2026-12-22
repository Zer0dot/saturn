//! Skill tools as an agent sees them: registration and fork gating, the
//! `use_skill` input gates and model-invocation flag, `browse_skills` search
//! and the `read_skill` hint.

use crate::common::{test_pool, ToolResultExt};
use crate::support::{fm, row, seed, write, SkillRig};
use saturn::db;
use saturn::skills::index::skill_row_from_parts;
use saturn::skills::models::{Frontmatter, SaturnSidecar};
use saturn::skills::{invoke, storage};
use saturn::tools::{self, ToolResult};
use serde_json::json;

#[test]
fn skill_tools_are_registered_and_fork_gated() {
    let names = tools::builtin_tool_names();
    let defs = tools::get_tool_definitions();
    // Authoring mutates canvas state and use_skill would fork a fork;
    // read-only discovery stays available so forks can still inspect.
    for (tool, fork_disabled) in [
        ("use_skill", true),
        ("browse_skills", false),
        ("read_skill", false),
        ("create_skill", true),
        ("fork_skill", true),
        ("update_skill", true),
        ("delete_skill", true),
    ] {
        assert!(
            names.contains(&tool),
            "{tool} must be in builtin_tool_names()"
        );
        assert!(
            defs.iter().any(|d| d.name.as_str() == tool),
            "{tool} must be in get_tool_definitions()"
        );
        assert_eq!(
            tools::is_ephemeral_disabled(tool),
            fork_disabled,
            "{tool}: ephemeral deny-list"
        );
    }
}

#[tokio::test]
async fn exec_wires_missing_and_zero_match_input_gates() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |_| {});
    let body = "Write $title with $content";
    seed(&pool, rig.skills.path(), "write-memory", "d", body).await;

    let zero_match = json!({
        "name": "write-memory",
        "inputs": {"target_file": "f", "instruction": "i"}
    });
    let error = rig.run("agent-1", "use_skill", zero_match).await.err();
    assert!(
        error.contains("$title, $content"),
        "must list slots: {error}"
    );
    assert!(
        error.contains("target_file"),
        "must list supplied keys: {error}"
    );
    let missing = json!({"name": "write-memory"});
    let error = rig.run("agent-1", "use_skill", missing).await.err();
    assert!(error.contains("requires inputs"), "got: {error}");

    // Desynced index: the DB row claims a hint, SKILL.md is argless.
    write(rig.skills.path(), "desync", "d", "Just tidy up.");
    let stale = db::Skill {
        argument_hint: Some("[stale-hint]".into()),
        ..row("desync", "d")
    };
    db::upsert_skill(&pool, &stale).await.unwrap();
    let desync = json!({"name": "desync"});
    // The fork spawn may fail later; only the gate's verdict matters.
    if let ToolResult::Error(e) = rig.run("agent-1", "use_skill", desync.clone()).await {
        assert!(!e.contains("requires inputs"), "stale DB hint gated: {e}");
    }
    // read_skill teaches the contract the gate enforces: the file's hint.
    let read = rig.run("agent-1", "read_skill", desync).await.ok();
    assert!(
        read["argument_hint"].is_null(),
        "read_skill must surface the file hint, got: {}",
        read["argument_hint"]
    );
}

#[tokio::test]
async fn browse_searches_and_use_skill_refuses_user_only_skills() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |_| {});
    let root = rig.skills.path();
    for (name, description) in [
        ("release-notes", "Generate release notes from a diff"),
        ("bisect-flaky", "Find a flaky test via bisection"),
    ] {
        seed(&pool, root, name, description, "body").await;
    }
    let user_only = Frontmatter {
        disable_model_invocation: Some(true),
        ..fm("user-only", "only humans")
    };
    let sidecar = SaturnSidecar::default();
    storage::write_skill(root, "user-only", &user_only, "body", &sidecar, false).unwrap();
    let indexed = skill_row_from_parts("user-only", &user_only, &sidecar, "user-only", 1);
    db::upsert_skill(&pool, &indexed).await.unwrap();

    let browse = async |args| rig.run("agent-1", "browse_skills", args).await.ok();
    let found = browse(json!({"query": "flaky"})).await;
    let skills = found["skills"].as_array().unwrap();
    let names: Vec<_> = skills.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["bisect-flaky"]);
    let all = browse(json!({})).await;
    let listed = all["skills"].as_array().unwrap();
    let flagged = listed.iter().find(|s| s["name"] == "user-only").unwrap();
    assert_eq!(
        flagged["agent_invocable"], false,
        "a user-only skill stays indexed and browseable"
    );

    let refused = rig
        .run("agent-1", "use_skill", json!({"name": "user-only"}))
        .await
        .err();
    assert!(refused.contains("user-invocation-only"), "{refused}");
}

#[test]
fn effort_tier_mapping_reachable_from_public_api() {
    assert_eq!(invoke::effort_to_tier(Some("low")), Some("cheap"));
    assert_eq!(invoke::effort_to_tier(Some("high")), Some("normal"));
    assert_eq!(invoke::effort_to_tier(Some("max")), Some("powerful"));
    assert_eq!(invoke::effort_to_tier(None), None);
}
