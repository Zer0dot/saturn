//! Skill tools as an agent sees them: registration and fork gating, the
//! `use_skill` input gates, inline refusal and model-invocation flag,
//! `browse_skills` search, and what `read_skill` gives to follow a skill.

use crate::common::{create_test_agent, exec, scalar, test_pool, ToolResultExt};
use crate::support::{fm, row, seed, write, SkillRig};
use saturn::db;
use saturn::skills::index::skill_row_from_parts;
use saturn::skills::models::{Frontmatter, SaturnSidecar};
use saturn::skills::{invoke, storage};
use saturn::tools::{self, execute_tool, ToolContext, ToolResult};
use serde_json::json;
use std::path::{Path, PathBuf};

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

#[tokio::test]
async fn inline_use_is_refused_in_favour_of_read_skill() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |_| {});
    let root = rig.skills.path();
    seed(&pool, root, "tidy", "Tidies.", "Sweep $area well.").await;
    let caller = create_test_agent(&pool, "caller", None).await.id;
    let forks = "SELECT COUNT(*) FROM agents WHERE ephemeral_parent_id IS NOT NULL";
    let mut events = rig.tools.events.subscribe();

    for args in [
        json!({"name": "tidy", "mode": "inline", "inputs": {"area": "it"}}),
        json!({"name": "tidy", "mode": "inline"}),
        json!({"name": "tidy", "mode": "inline", "background": true}),
    ] {
        let error = rig.run(&caller, "use_skill", args).await.err();
        assert!(error.contains("read_skill"), "{error}");
        assert!(error.contains("tidy"), "{error}");
        assert!(!error.contains("Sweep"), "the procedure leaked: {error}");
    }
    assert!(events.try_recv().is_err(), "a refused call emits nothing");
    assert_eq!(scalar::<i64>(&pool, forks, &[]).await, 0);
    let skill = db::get_skill(&pool, "tidy").await.unwrap().unwrap();
    assert_eq!(skill.last_used_at, None);

    let args = json!({"name": "tidy", "inputs": {"area": "it"}, "background": true});
    let run = rig.run(&caller, "use_skill", args).await.ok();
    assert_eq!(run["mode"], "contextual");
    assert_eq!(scalar::<i64>(&pool, forks, &[]).await, 1);
}

#[test]
fn new_tool_lists_offer_no_inline_mode() {
    let defs = tools::get_tool_definitions();
    let tool = defs.iter().find(|d| d.name.as_str() == "use_skill");
    let tool = tool.unwrap();
    let mode = &tool.schema.as_ref().unwrap()["properties"]["mode"];
    assert_eq!(mode["enum"], json!(["isolated", "contextual"]));
    assert!(!json!(tool).to_string().contains("inline"));
    assert!(tool.description.as_ref().unwrap().contains("read_skill"));
}

/// Indexes `name` from a hand-written SKILL.md.
async fn seed_raw(rig: &SkillRig, name: &str, markdown: &str) {
    let dir = rig.skills.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), markdown).unwrap();
    let root = rig.skills.path();
    saturn::skills::index::reindex_skills(&rig.tools.pool, root, "default")
        .await
        .unwrap();
}

#[tokio::test]
async fn read_skill_gives_all_that_following_a_skill_takes() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |_| {});
    let markdown = "---\nname: report\ndescription: d\nallowed-tools: Bash\nmode: inline\n\
                    context: inline\n---\nFill docs/form.md for $who.\n";
    seed_raw(&rig, "report", markdown).await;
    let root = rig.skills.path();
    storage::write_supporting_file(root, "report", "docs/form.md", b"Dear $who,\n").unwrap();
    let agent = create_test_agent(&pool, "reader", None).await.id;
    let own = rig.workspace.path().join(".skill-report");
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("mine.md"), "edited").unwrap();

    let args = json!({"name": "report"});
    let skill = rig.run(&agent, "read_skill", args).await.ok();
    assert_eq!(skill["body"], "Fill docs/form.md for $who.\n");
    assert_eq!(skill["frontmatter"]["allowed-tools"], "Bash");
    assert_eq!(skill["files"][0]["path"], "docs/form.md");
    let note = skill["note"].as_str().unwrap();
    assert!(note.contains("`read_skill` and its `file` path"), "{note}");
    assert!(note.contains("Auto Mode"), "{note}");
    let args = json!({"name": "report", "file": skill["files"][0]["path"]});
    let form = rig.run(&agent, "read_skill", args.clone()).await.ok();
    let expected = json!({"name": "report", "file": "docs/form.md", "content": "Dear $who,\n"});
    assert_eq!(form, expected);

    // Reading writes nothing, and needs no workspace.
    let left: Vec<_> = walk(rig.workspace.path());
    assert_eq!(left, [own.clone(), own.join("mine.md")]);
    assert_eq!(std::fs::read(own.join("mine.md")).unwrap(), b"edited");
    let bare = rig.tools.run(&agent, "read_skill", args).await.ok();
    assert_eq!(bare, expected);
}

/// Every path below `dir`, sorted.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

#[tokio::test]
async fn read_skill_opens_only_listed_text_files_within_the_size_limit() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |config| config.skills.max_skill_size_bytes = 200);
    let root = rig.skills.path();
    for name in ["report", "other"] {
        seed(&pool, root, name, "d", "body").await;
        storage::write_supporting_file(root, name, "a.md", b"secret").unwrap();
    }
    let dir = root.join("report");
    std::fs::write(root.join("root.md"), "secret").unwrap();
    std::fs::write(dir.join("full.md"), "x".repeat(200)).unwrap();
    std::fs::write(dir.join("big.md"), "x".repeat(201)).unwrap();
    std::fs::write(dir.join("latin.md"), b"caf\xe9").unwrap();
    std::fs::write(dir.join("nul.md"), b"a\0b").unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), "secret").unwrap();
    let link = |to: &Path, name: &str| std::os::unix::fs::symlink(to, dir.join(name)).unwrap();
    link(outside.path(), "outside.md");
    link(&root.join("other/a.md"), "sibling.md");
    link(&root.join("other"), "linked");
    link(&dir.join("a.md"), "own.md");
    let mut mkfifo = std::process::Command::new("mkfifo");
    let made = mkfifo.arg(dir.join("pipe.md")).status().unwrap();
    assert!(made.success());

    let absolute = dir.join("a.md").display().to_string();
    let none = "has no file";
    for (file, said) in [
        ("../root.md", none),
        ("../other/a.md", none),
        ("../report/a.md", none),
        (&absolute, none),
        ("outside.md", none),
        ("sibling.md", none),
        ("linked/a.md", none),
        ("own.md", none),
        ("pipe.md", none),
        ("missing.md", none),
        ("", none),
        ("SKILL.md", none),
        ("_saturn.yaml", none),
        ("big.md", "201 bytes, over the 200-byte limit"),
        ("latin.md", "is not a text file"),
        ("nul.md", "is not a text file"),
    ] {
        let args = json!({"name": "report", "file": file});
        let error = rig.run("agent-1", "read_skill", args).await.err();
        assert!(error.contains(said), "{file}: {error}");
        assert!(!error.contains("secret"), "{file}: {error}");
    }
    let args = json!({"name": "report", "file": "full.md"});
    let full = rig.run("agent-1", "read_skill", args).await.ok();
    assert_eq!(full["content"], "x".repeat(200));
    let args = json!({"name": "nothing", "file": "a.md"});
    let error = rig.run("agent-1", "read_skill", args).await.err();
    assert!(error.contains("No skill named 'nothing'"), "{error}");
}

#[tokio::test]
async fn read_skill_does_not_invite_an_agent_to_follow_a_user_only_skill() {
    let pool = test_pool().await;
    let rig = SkillRig::new(&pool, |_| {});
    let markdown =
        "---\nname: launch\ndescription: d\ndisable-model-invocation: true\n---\nLaunch.\n";
    seed_raw(&rig, "launch", markdown).await;
    storage::write_supporting_file(rig.skills.path(), "launch", "a.md", b"a").unwrap();
    let agent = create_test_agent(&pool, "reader", None).await.id;

    let args = json!({"name": "launch", "mode": "inline"});
    let refused = rig.run(&agent, "use_skill", args.clone()).await.err();
    assert!(refused.contains("user-invocation-only"), "{refused}");
    assert!(!refused.contains("read_skill"), "{refused}");
    let read = rig.run(&agent, "read_skill", args).await.ok();
    assert_eq!(read["body"], "Launch.\n");
    assert!(read.get("note").is_none());
    let args = json!({"name": "launch", "file": "a.md"});
    let refused = rig.run(&agent, "read_skill", args).await.err();
    assert!(refused.contains("user-invocation-only"), "{refused}");
}

/// `(use_count, attachment last use, canvas-wide last use)` of `name`.
async fn usage(rig: &SkillRig, agent: &str, name: &str) -> (i64, Option<i64>, Option<i64>) {
    let pool = &rig.tools.pool;
    let meta = db::get_skill_attachment(pool, agent, name).await.unwrap();
    let meta = meta.expect("attached");
    let skill = db::get_skill(pool, name).await.unwrap().unwrap();
    (meta.use_count, meta.last_used_at, skill.last_used_at)
}

/// A rig with `report` (plus `a.md`) and user-only `launch`, both attached to
/// the returned agent.
async fn attached_rig(pool: &sqlx::SqlitePool) -> (SkillRig, String) {
    let rig = SkillRig::new(pool, |_| {});
    let agent = create_test_agent(pool, "reader", None).await.id;
    for (name, flag) in [
        ("report", ""),
        ("launch", "disable-model-invocation: true\n"),
    ] {
        let markdown = format!("---\nname: {name}\ndescription: d\n{flag}---\nDo it.\n");
        seed_raw(&rig, name, &markdown).await;
        storage::write_supporting_file(rig.skills.path(), name, "a.md", b"a").unwrap();
        db::attach_skill(pool, &agent, name, db::AttachedBy::User, 1)
            .await
            .unwrap();
    }
    (rig, agent)
}

#[tokio::test]
async fn each_body_read_counts_as_a_use_and_emits_nothing() {
    let pool = test_pool().await;
    let (rig, agent) = attached_rig(&pool).await;
    let mut events = rig.tools.events.subscribe();
    let start = chrono::Utc::now().timestamp();
    for count in 1..=2 {
        let args = json!({"name": "report"});
        rig.run(&agent, "read_skill", args).await.ok();
        let (uses, attachment, canvas) = usage(&rig, &agent, "report").await;
        assert_eq!(uses, count);
        assert!(attachment >= Some(start), "{attachment:?}");
        assert!(canvas >= Some(start), "{canvas:?}");
    }
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn file_failed_and_user_only_reads_are_not_uses() {
    let pool = test_pool().await;
    let (rig, agent) = attached_rig(&pool).await;
    let read = async |args| rig.run(&agent, "read_skill", args).await;
    read(json!({"name": "report", "file": "a.md"})).await.ok();
    read(json!({"name": "launch"})).await.ok();
    read(json!({"name": "report", "file": "no.md"})).await.err();
    read(json!({"name": "launch", "file": "a.md"})).await.err();
    read(json!({"name": "unknown"})).await.err();
    std::fs::write(rig.skills.path().join("report/SKILL.md"), "---\nname: [").unwrap();
    read(json!({"name": "report"})).await.err();
    for name in ["report", "launch"] {
        assert_eq!(usage(&rig, &agent, name).await, (0, None, None), "{name}");
    }
}

#[tokio::test]
async fn a_skill_fork_reading_its_skill_is_not_a_second_use() {
    let pool = test_pool().await;
    let (rig, agent) = attached_rig(&pool).await;
    let args = json!({"name": "report", "background": true});
    let run = rig.run(&agent, "use_skill", args).await.ok();
    assert_eq!(usage(&rig, &agent, "report").await.0, 1);
    for sql in [
        "UPDATE agent_skills SET last_used_at = 5",
        "UPDATE skills SET last_used_at = 5",
    ] {
        exec(&pool, sql, &[]).await;
    }

    let fork = ToolContext {
        ephemeral_parent_id: Some(&agent),
        ..rig.ctx(run["fork_id"].as_str().unwrap())
    };
    let args = json!({"name": "report"});
    let read = execute_tool(&fork, "read_skill", &args).await.ok();
    assert_eq!(read["body"], "Do it.\n");
    let unchanged = (1, Some(5), Some(5));
    assert_eq!(usage(&rig, &agent, "report").await, unchanged);
}

#[tokio::test]
async fn a_read_survives_a_failed_usage_record() {
    let pool = test_pool().await;
    let (rig, agent) = attached_rig(&pool).await;
    let sql = "CREATE TRIGGER no_usage BEFORE UPDATE ON agent_skills \
               BEGIN SELECT RAISE(ABORT, 'blocked'); END";
    exec(&pool, sql, &[]).await;
    let args = json!({"name": "report"});
    let read = rig.run(&agent, "read_skill", args).await.ok();
    assert_eq!(read["body"], "Do it.\n");
    assert_eq!(usage(&rig, &agent, "report").await, (0, None, None));
}

#[test]
fn effort_tier_mapping_reachable_from_public_api() {
    assert_eq!(invoke::effort_to_tier(Some("low")), Some("cheap"));
    assert_eq!(invoke::effort_to_tier(Some("high")), Some("normal"));
    assert_eq!(invoke::effort_to_tier(Some("max")), Some("powerful"));
    assert_eq!(invoke::effort_to_tier(None), None);
}
