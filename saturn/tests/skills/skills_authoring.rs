//! Agent skill authoring: the `create/update/fork/delete/read_skill` tools,
//! the ownership ACL, reindexing from disk, and supporting-file staging into
//! a skill fork's workspace.

use crate::common::{
    ask_callback, callback_row, create_test_agent, exec, test_pool, ToolResultExt,
};
use crate::support::{fm, row, write, SkillRig};
use saturn::db::{self, AgentStatus, MessageSender};
use saturn::skills::index::reindex_skills;
use saturn::skills::models::SaturnSidecar;
use saturn::skills::run::{spawn_skill_fork, SkillForkParams};
use saturn::skills::{ownership, storage};
use saturn::tools::{execute_tool, ToolContext};
use serde_json::json;
use std::path::Path;
use tempfile::TempDir;
use tokio::sync::broadcast;

const ONE_MIB: usize = 1024 * 1024;

fn owned(name: &str, owner: Option<&str>) -> db::Skill {
    db::Skill {
        created_by_agent_id: owner.map(String::from),
        ..row(name, "d")
    }
}

/// Rig with workspace isolation on, and the agent `author` who uses it.
async fn authoring() -> (SkillRig, String) {
    let pool = test_pool().await;
    let author = create_test_agent(&pool, "author", None).await.id;
    let rig = SkillRig::new(&pool, |config| config.workspace.enabled = true);
    (rig, author)
}

/// `bytes` after its closing `---` frontmatter line.
fn fixture_body(bytes: &[u8]) -> &[u8] {
    assert!(bytes.starts_with(b"---\n"));
    let close = bytes
        .windows(5)
        .position(|window| window == b"\n---\n")
        .expect("fixture frontmatter closes");
    &bytes[close + 5..]
}

fn archive_is_empty(skills: &Path) -> bool {
    skills
        .join("_archived")
        .read_dir()
        .unwrap()
        .next()
        .is_none()
}

#[tokio::test]
async fn ownership_acl_owner_nonowner_decay_and_imported() {
    let pool = test_pool().await;
    let owner = create_test_agent(&pool, "owner", None).await.id;
    let other = create_test_agent(&pool, "other", None).await.id;
    let can_edit = async |skill: &db::Skill, editor: &str| {
        ownership::can_edit(&pool, skill, editor, "default")
            .await
            .unwrap()
    };
    let skill = owned("owned", Some(&owner));

    assert!(can_edit(&skill, &owner).await, "the owner may edit");
    assert!(
        !can_edit(&skill, &other).await,
        "a non-owner may not while the owner is alive"
    );
    let imported = owned("imported", None);
    assert!(
        can_edit(&imported, &other).await,
        "unowned: anyone may edit"
    );
    let ghost = owned("ghost", Some("no-such-agent"));
    assert!(can_edit(&ghost, &other).await, "a vanished owner releases");

    let set = async |from, to| {
        db::transition_agent_status(&pool, &owner, from, to)
            .await
            .unwrap()
    };
    set(AgentStatus::Idle, AgentStatus::Errored).await;
    assert!(
        !can_edit(&skill, &other).await,
        "an errored (non-terminated) owner still holds the edit lock"
    );
    set(AgentStatus::Errored, AgentStatus::Terminated).await;
    assert!(
        can_edit(&skill, &other).await,
        "a terminated owner releases the edit lock"
    );
}

#[tokio::test]
async fn authored_skill_attributes_creator_and_survives_reindex() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "author", None).await.id;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    storage::ensure_root(root).unwrap();
    let frontmatter = fm("release-notes", "Generate release notes from a diff.");
    let sidecar = SaturnSidecar {
        created_by_agent_id: Some(agent.clone()),
        created_at: 1_000,
        updated_at: 1_000,
        ..Default::default()
    };
    let name = "release-notes";
    storage::write_skill(root, name, &frontmatter, "# body\n", &sidecar, false).unwrap();
    let indexed =
        saturn::skills::index::skill_row_from_parts(name, &frontmatter, &sidecar, name, 1_000);
    db::upsert_skill(&pool, &indexed).await.unwrap();
    let owner = db::get_skill(&pool, name).await.unwrap().unwrap();
    assert_eq!(owner.created_by_agent_id.as_deref(), Some(agent.as_str()));

    // A restart drops the index and rebuilds it from disk.
    db::delete_skill(&pool, name).await.unwrap();
    reindex_skills(&pool, root, "default").await.unwrap();
    let reindexed = db::get_skill(&pool, name).await.unwrap().unwrap();
    assert_eq!(
        reindexed.created_by_agent_id.as_deref(),
        Some(agent.as_str()),
        "attribution survives a reindex (read back from _saturn.yaml)"
    );
}

#[test]
fn soft_delete_if_present_archives_then_reports_ghost() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    storage::ensure_root(root).unwrap();
    write(root, "gone", "d", "# b\n");

    let moved = storage::soft_delete_skill_if_present(root, "gone").unwrap();
    assert!(moved.is_some());
    assert!(!root.join("gone").exists());
    assert!(
        storage::soft_delete_skill_if_present(root, "gone")
            .unwrap()
            .is_none(),
        "a ghost (no files) is Ok(None), not an error, so deletes proceed"
    );
}

#[tokio::test]
async fn reindex_of_an_empty_or_archived_only_root_keeps_index_rows() {
    for (archived, why) in [
        (false, "an empty skills dir must not mass-purge the index"),
        (
            true,
            "_archived content is not live skills; the purge guard must hold",
        ),
    ] {
        let pool = test_pool().await;
        let tmp = TempDir::new().unwrap();
        storage::ensure_root(tmp.path()).unwrap();
        if archived {
            let old = tmp.path().join("_archived").join("old-20260101-abcd");
            std::fs::create_dir_all(&old).unwrap();
            std::fs::write(old.join("SKILL.md"), "---\nname: old\n---\n").unwrap();
        }
        db::upsert_skill(&pool, &owned("survivor", None))
            .await
            .unwrap();

        reindex_skills(&pool, tmp.path(), "default").await.unwrap();
        let survivor = db::get_skill(&pool, "survivor").await.unwrap();
        assert!(survivor.is_some(), "{why}");
    }
}

#[tokio::test]
async fn reindex_ignores_incomplete_creates_before_the_empty_root_guard() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let indexed = async |name: &str| db::get_skill(&pool, name).await.unwrap().is_some();
    let staged = format!(".pending.creating-{}", uuid::Uuid::new_v4());
    let staged_dir = root.join(&staged);
    std::fs::create_dir(&staged_dir).unwrap();
    let marker = staged_dir.join("SKILL.md");
    let staged_md = storage::render_skill_md(&fm("pending", "not published"), "# Body").unwrap();
    std::fs::write(&marker, &staged_md).unwrap();
    db::upsert_skill(&pool, &owned("survivor", None))
        .await
        .unwrap();

    reindex_skills(&pool, root, "default").await.unwrap();
    assert!(indexed("survivor").await);
    assert!(!indexed(&staged).await);
    assert!(!indexed("pending").await);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), staged_md);

    // A genuine skill (including a hand-installed near miss) makes the
    // root non-empty again: normal indexing and orphan pruning resume.
    let owner = create_test_agent(&pool, "owner", None).await.id;
    let sidecar = SaturnSidecar {
        created_by_agent_id: Some(owner.clone()),
        ..Default::default()
    };
    let published = fm("published", "live definition");
    storage::write_skill(root, "published", &published, "# Body", &sidecar, false).unwrap();
    let near_miss = ".hand-installed.creating-not-a-uuid";
    let near_dir = root.join(near_miss);
    std::fs::create_dir(&near_dir).unwrap();
    std::fs::write(near_dir.join("SKILL.md"), &staged_md).unwrap();

    reindex_skills(&pool, root, "default").await.unwrap();
    let published = db::get_skill(&pool, "published").await.unwrap().unwrap();
    assert_eq!(published.description, "live definition");
    assert_eq!(
        published.created_by_agent_id.as_deref(),
        Some(owner.as_str())
    );
    assert!(indexed(near_miss).await);
    assert!(!indexed("survivor").await);
    assert!(!indexed(&staged).await);
    assert!(!indexed("pending").await);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), staged_md);
}

#[tokio::test]
async fn reindex_still_drops_orphan_rows_when_dir_is_nonempty() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    storage::ensure_root(tmp.path()).unwrap();
    write(tmp.path(), "on-disk", "still on disk", "# body\n");
    for name in ["on-disk", "ghost"] {
        db::upsert_skill(&pool, &owned(name, None)).await.unwrap();
    }

    reindex_skills(&pool, tmp.path(), "default").await.unwrap();
    assert!(db::get_skill(&pool, "on-disk").await.unwrap().is_some());
    assert!(
        db::get_skill(&pool, "ghost").await.unwrap().is_none(),
        "orphan rows still purge when the dir has skills"
    );
}

fn params<'a>(
    host: &'a str,
    skills_dir: &'a str,
    workspace_root: Option<&'a str>,
) -> SkillForkParams<'a> {
    SkillForkParams {
        skill_name: "with-files",
        rendered_body: "See reference.md.",
        allowed_tools: &[],
        asker: MessageSender::System,
        caller_label: "test".into(),
        parent_agent_id: host,
        snapshot: None,
        model: None,
        model_tier: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir,
        workspace_root,
        bash_user: None,
    }
}

/// Spawns an isolated fork of the skill `with-files` carrying `files`,
/// staging into `workspace` when given; returns the fork id and its seed.
async fn spawn_fork(files: &[(&str, &[u8])], workspace: Option<&Path>) -> (String, String) {
    let pool = test_pool().await;
    let host = create_test_agent(&pool, "host", None).await;
    let skills = TempDir::new().unwrap();
    storage::ensure_root(skills.path()).unwrap();
    write(skills.path(), "with-files", "A skill.", "See reference.md.");
    for (path, bytes) in files {
        storage::write_supporting_file(skills.path(), "with-files", path, bytes).unwrap();
    }
    let (events, _rx) = broadcast::channel(16);
    let skills_dir = skills.path().to_str().unwrap();
    let workspace = workspace.map(|dir| dir.to_str().unwrap());
    let (fork, _) = spawn_skill_fork(&pool, &events, params(&host.id, skills_dir, workspace))
        .await
        .map_err(|e| e.message().to_string())
        .unwrap();
    let history = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(history.len(), 1, "an isolated fork sees only its seed");
    let seed = history[0].content.first_text().unwrap().to_string();
    (fork.id, seed)
}

#[tokio::test]
async fn skill_fork_stages_supporting_files_into_workspace() {
    let workspace = TempDir::new().unwrap();
    let files: [(&str, &[u8]); 2] = [
        ("reference.md", b"REF CONTENT"),
        ("examples/note.md", b"NESTED"),
    ];
    let (fork, seed) = spawn_fork(&files, Some(workspace.path())).await;

    let staged = workspace.path().join("agents").join(&fork).join("skill");
    for (path, bytes) in files {
        let copy = std::fs::read(staged.join(path)).unwrap();
        assert_eq!(copy, bytes, "{path} is staged under ./skill/ by subpath");
    }
    assert!(
        seed.contains("./skill/"),
        "seed must point the fork at the staged ./skill/ files"
    );
}

#[tokio::test]
async fn skill_fork_with_files_but_workspace_off_degrades() {
    let (_, seed) = spawn_fork(&[("reference.md", b"REF")], None).await;
    assert!(
        seed.contains("could not be staged"),
        "seed must tell the fork its files are unavailable when workspace is off"
    );
}

#[tokio::test]
async fn skill_fork_without_files_creates_no_skill_dir() {
    let workspace = TempDir::new().unwrap();
    let (fork, _) = spawn_fork(&[], Some(workspace.path())).await;
    let staged = workspace.path().join("agents").join(&fork).join("skill");
    assert!(
        !staged.exists(),
        "no supporting files → no ./skill/ dir staged"
    );
}

#[tokio::test]
async fn delete_skill_tool_archives_dir_and_drops_index_row() {
    let (rig, author) = authoring().await;
    let create = json!({
        "name": "doomed", "description": "A skill to delete.", "body": "body", "force": true
    });
    rig.run(&author, "create_skill", create).await.ok();

    rig.run(&author, "delete_skill", json!({"name": "doomed"}))
        .await
        .ok();

    let indexed = db::get_skill(&rig.tools.pool, "doomed").await.unwrap();
    assert!(indexed.is_none());
    assert!(!storage::skill_dir(rig.skills.path(), "doomed").exists());
    assert!(
        !archive_is_empty(rig.skills.path()),
        "archived copy must remain under _archived/"
    );
}

#[tokio::test]
async fn authoring_body_file_create_update_and_literal_compatibility() {
    let (rig, author) = authoring().await;
    let relative_source = b"---\nname: source\ndescription: ignored\n---\n\n# From file\n";
    std::fs::write(rig.workspace.path().join("source.md"), relative_source).unwrap();
    let create = json!({
        "name": "file-backed",
        "description": "A distinct file-backed authoring fixture.",
        "body_file": "source.md",
        "strip_yaml_frontmatter": true,
        "force": true
    });
    let created = rig.run(&author, "create_skill", create).await.ok();
    assert_eq!(created["status"], "created");
    assert_eq!(
        rig.body("file-backed").as_bytes(),
        fixture_body(relative_source)
    );

    let absolute = rig.workspace.path().join("absolute.md");
    let unstripped = "---\nsource: nested\n---\nkept exactly\n";
    std::fs::write(&absolute, unstripped).unwrap();
    for (update, body, why) in [
        (
            json!({"body": "literal\nbody\n"}),
            "literal\nbody\n",
            "a literal body",
        ),
        (
            json!({"description": "Metadata only."}),
            "literal\nbody\n",
            "a metadata-only update keeps the body",
        ),
        (
            json!({"body_file": absolute}),
            unstripped,
            "an absolute body_file is kept verbatim without stripping",
        ),
    ] {
        let mut update = update;
        update["name"] = json!("file-backed");
        rig.run(&author, "update_skill", update).await.ok();
        assert_eq!(rig.body("file-backed"), body, "{why}");
    }

    let shared_source = rig
        .shared
        .path()
        .join("canvas-skills/skills/upstream/SKILL.md");
    std::fs::create_dir_all(shared_source.parent().unwrap()).unwrap();
    let shared_bytes = b"---\nname: upstream\ndescription: d\n...\nshared body\n";
    std::fs::write(&shared_source, shared_bytes).unwrap();
    let update = json!({
        "name": "file-backed",
        "body_file": shared_source,
        "strip_yaml_frontmatter": true
    });
    rig.run(&author, "update_skill", update).await.ok();
    let expected = b"shared body\n";
    assert_eq!(rig.body("file-backed").as_bytes(), expected);
    let read = rig
        .run(&author, "read_skill", json!({"name": "file-backed"}))
        .await
        .ok();
    assert_eq!(read["body"].as_str().unwrap().as_bytes(), expected);
}

#[tokio::test]
async fn update_rejects_exact_limit_body_file_without_mutating_disk_or_index() {
    let (rig, author) = authoring().await;
    let create = json!({
        "name": "limit-update",
        "description": "A fixture for transactional update size validation.",
        "body": "old body",
        "force": true
    });
    rig.run(&author, "create_skill", create).await.ok();
    let skill_dir = storage::skill_dir(rig.skills.path(), "limit-update");
    let snapshot = async || {
        let index = db::get_skill(&rig.tools.pool, "limit-update")
            .await
            .unwrap();
        (
            std::fs::read(skill_dir.join("SKILL.md")).unwrap(),
            std::fs::read(skill_dir.join("_saturn.yaml")).unwrap(),
            serde_json::to_value(index.unwrap()).unwrap(),
        )
    };
    let before = snapshot().await;
    let exact_limit = vec![b'x'; ONE_MIB];
    std::fs::write(rig.workspace.path().join("exact-limit.md"), exact_limit).unwrap();

    let update = json!({"name": "limit-update", "body_file": "exact-limit.md"});
    let error = rig.run(&author, "update_skill", update).await.err();
    assert!(error.contains("Skill exceeds"), "{error}");
    assert_eq!(snapshot().await, before);
}

#[tokio::test]
async fn authoring_crlf_body_file_is_byte_exact_after_create_and_update() {
    let (rig, author) = authoring().await;
    let stripped = b"---\r\nname: source\r\ndescription: ignored\r\n---\r\n# Created\r\n";
    std::fs::write(rig.workspace.path().join("stripped-crlf.md"), stripped).unwrap();
    let unstripped = b"---\r\nsource: nested\r\n---\r\n# Updated\r\n";
    std::fs::write(rig.workspace.path().join("unstripped-crlf.md"), unstripped).unwrap();
    let create = json!({
        "name": "crlf-file-backed",
        "description": "A CRLF body-file fixture.",
        "body_file": "stripped-crlf.md",
        "strip_yaml_frontmatter": true,
        "force": true
    });
    let update = json!({"name": "crlf-file-backed", "body_file": "unstripped-crlf.md"});
    for (tool, args, expected) in [
        ("create_skill", create, &b"# Created\r\n"[..]),
        ("update_skill", update, &unstripped[..]),
    ] {
        rig.run(&author, tool, args).await.ok();
        assert_eq!(rig.body("crlf-file-backed").as_bytes(), expected, "{tool}");
        let read = rig
            .run(&author, "read_skill", json!({"name": "crlf-file-backed"}))
            .await
            .ok();
        let body = read["body"].as_str().unwrap();
        assert_eq!(body.as_bytes(), expected, "{tool}: read_skill");
    }
}

#[tokio::test]
async fn authoring_exec_enforces_body_source_combinations() {
    let (rig, author) = authoring().await;
    let create = json!({
        "name": "updatable", "description": "Unique update fixture.", "body": "old",
        "force": true
    });
    rig.run(&author, "create_skill", create).await.ok();
    for (tool, args, error) in [
        (
            "create_skill",
            json!({"name": "missing", "description": "Unique."}),
            "Exactly one",
        ),
        (
            "create_skill",
            json!({"name": "both", "description": "Unique both.", "body": "a", "body_file": "b"}),
            "mutually exclusive",
        ),
        (
            "update_skill",
            json!({"name": "updatable", "body": "a", "body_file": "b"}),
            "mutually exclusive",
        ),
    ] {
        let message = rig.run(&author, tool, args).await.err();
        assert!(message.contains(error), "{tool}: {message}");
    }
    assert_eq!(rig.body("updatable"), "old");
}

#[test]
fn authoring_tool_schemas_publish_file_body_options() {
    for name in ["create_skill", "update_skill"] {
        let tool = saturn::tools::get_tool_definitions()
            .into_iter()
            .find(|tool| tool.name.as_str() == name)
            .unwrap();
        let schema = tool.schema.unwrap();
        assert!(schema["properties"]["body_file"].is_object(), "{name}");
        assert!(
            schema["properties"]["strip_yaml_frontmatter"].is_object(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn canonical_parallel_audit_body_file_sync_is_byte_exact() {
    if std::env::var_os("SATURN_VALIDATE_CANONICAL_PARALLEL_AUDIT").is_none() {
        eprintln!("SKIP: set SATURN_VALIDATE_CANONICAL_PARALLEL_AUDIT=1");
        return;
    }
    let shared = Path::new("/data/workspace/shared");
    let source = shared.join("canvas-skills/skills/parallel-audit/SKILL.md");
    assert!(
        source.is_file(),
        "canonical parallel-audit source is absent"
    );
    let source_bytes = std::fs::read(&source).unwrap();
    let expected = fixture_body(&source_bytes);

    let (rig, author) = authoring().await;
    let create = json!({
        "name": "parallel-audit",
        "description": "Canonical synchronization test target.",
        "body": "stale",
        "force": true
    });
    rig.run(&author, "create_skill", create).await.ok();
    let ctx = ToolContext {
        shared_dir: Some(shared),
        ..rig.ctx(&author)
    };
    let update = json!({
        "name": "parallel-audit",
        "body_file": source,
        "strip_yaml_frontmatter": true
    });
    let updated = execute_tool(&ctx, "update_skill", &update).await.ok();
    assert_eq!(updated["status"], "updated");

    assert_eq!(rig.body("parallel-audit").as_bytes(), expected);
    let read = rig
        .run(&author, "read_skill", json!({"name": "parallel-audit"}))
        .await
        .ok();
    assert_eq!(read["body"].as_str().unwrap().as_bytes(), expected);
}

#[tokio::test]
async fn create_rejects_exact_limit_body_without_payload_or_archive() {
    let (rig, author) = authoring().await;
    let exact_limit = vec![b'x'; ONE_MIB];
    std::fs::write(
        rig.workspace.path().join("exact-create-limit.md"),
        exact_limit,
    )
    .unwrap();
    let create = json!({
        "name": "limit-create",
        "description": "A fixture for transactional create size validation.",
        "body_file": "exact-create-limit.md",
        "force": true
    });

    let error = rig.run(&author, "create_skill", create).await.err();
    assert!(error.contains("Skill exceeds"), "{error}");
    assert!(!storage::skill_dir(rig.skills.path(), "limit-create").exists());
    let indexed = db::get_skill(&rig.tools.pool, "limit-create")
        .await
        .unwrap();
    assert!(indexed.is_none());
    assert!(
        archive_is_empty(rig.skills.path()),
        "a rejected create must not leave an archived payload"
    );
}

#[tokio::test]
async fn create_write_and_index_failures_leave_no_payload_or_archive() {
    let (rig, author) = authoring().await;
    let pool = &rig.tools.pool;
    exec(
        pool,
        "CREATE TRIGGER reject_skill_insert BEFORE INSERT ON skills \
         WHEN NEW.name = 'index-fail' BEGIN SELECT RAISE(FAIL, 'injected index failure'); END",
        &[],
    )
    .await;
    let index_fail = json!({
        "name": "index-fail",
        "description": "A fixture for transactional create index rollback.",
        "body": "body",
        "force": true
    });
    for (create, error) in [
        (
            json!({
                "name": "write-fail",
                "description": "A fixture that deterministically fails staged supporting file output.",
                "body": "body",
                "files": [
                    {"path": "node.md", "content": "first"},
                    {"path": "node.md/child.md", "content": "second"}
                ],
                "force": true
            }),
            "Failed to write skill",
        ),
        (index_fail.clone(), "Failed to index skill"),
    ] {
        let name = create["name"].as_str().unwrap().to_string();
        let message = rig.run(&author, "create_skill", create).await.err();
        assert!(message.contains(error), "{name}: {message}");
        assert!(
            !storage::skill_dir(rig.skills.path(), &name).exists(),
            "{name}"
        );
        assert!(
            db::get_skill(pool, &name).await.unwrap().is_none(),
            "{name}"
        );
        assert!(
            archive_is_empty(rig.skills.path()),
            "{name}: failed creates must not consume archive storage"
        );
    }
    exec(pool, "DROP TRIGGER reject_skill_insert", &[]).await;

    let created = rig.run(&author, "create_skill", index_fail).await.ok();
    assert_eq!(created["status"], "created");
}

#[tokio::test]
async fn fork_skill_gives_the_caller_an_attached_copy_it_can_edit() {
    let (rig, author) = authoring().await;
    let pool = &rig.tools.pool;
    let owner = create_test_agent(pool, "owner", None).await.id;
    let root = rig.skills.path();
    storage::ensure_root(root).unwrap();
    let frontmatter = fm("team-guide", "The team's review procedure.");
    let sidecar = SaturnSidecar {
        created_by_agent_id: Some(owner),
        created_at: 1,
        updated_at: 1,
        ..Default::default()
    };
    let name = "team-guide";
    storage::write_skill(root, name, &frontmatter, "theirs\n", &sidecar, false).unwrap();
    let indexed =
        saturn::skills::index::skill_row_from_parts(name, &frontmatter, &sidecar, name, 1);
    assert!(db::claim_skill(pool, &indexed, "default").await.unwrap());
    db::attach_skill(pool, &author, name, db::AttachedBy::User, 1)
        .await
        .unwrap();
    let edit = json!({"name": "team-guide", "body": "mine\n"});
    rig.run(&author, "update_skill", edit).await.err();

    let fork = json!({"source": "team-guide", "name": "my-guide"});
    let forked = rig.run(&author, "fork_skill", fork.clone()).await.ok();

    assert_eq!(forked["status"], "forked");
    assert_eq!(forked["attached"], true);
    let copy = db::get_skill(pool, "my-guide").await.unwrap().unwrap();
    assert_eq!(copy.created_by_agent_id.as_deref(), Some(author.as_str()));
    let attached: Vec<String> = db::list_attached_skills(pool, &author)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.skill.name)
        .collect();
    assert_eq!(attached, ["my-guide", "team-guide"]);
    let edit = json!({"name": "my-guide", "body": "mine\n"});
    rig.run(&author, "update_skill", edit).await.ok();
    assert_eq!(rig.body("my-guide"), "mine\n");
    assert_eq!(rig.body("team-guide"), "theirs\n");

    let again = rig.run(&author, "fork_skill", fork).await.err();
    assert!(again.contains("already exists"), "{again}");
}

#[tokio::test]
async fn skill_fork_callback_retains_provenance_without_reclassifying_literal_questions() {
    let pool = test_pool().await;
    let host = create_test_agent(&pool, "Atlas", None).await.id;
    let root = TempDir::new().unwrap();
    let skills_dir = root.path().to_str().unwrap();
    let (events, _) = broadcast::channel(16);
    for asker in [
        MessageSender::Agent(host.clone()),
        MessageSender::User("user".into()),
    ] {
        let params = SkillForkParams {
            skill_name: "review-build",
            rendered_body: "Review the build.",
            asker,
            caller_label: host.clone(),
            ..params(&host, skills_dir, None)
        };
        let (_, callback) = spawn_skill_fork(&pool, &events, params)
            .await
            .map_err(|error| error.message().to_owned())
            .unwrap();
        let rows = db::get_asked_questions_for_agent(&pool, &host, 50, 0)
            .await
            .unwrap();
        let persisted = rows.iter().find(|row| row.id == callback.id).unwrap();
        assert_eq!(persisted.skill_name.as_deref(), Some("review-build"));
        assert_eq!(
            serde_json::to_value(persisted).unwrap()["skill_name"],
            "review-build"
        );
    }
    let asker = MessageSender::Agent(host.clone());
    let ordinary = ask_callback(&pool, &asker, Some(&host), 60, "skill:review-build").await;
    assert!(callback_row(&pool, &ordinary.id).await.skill_name.is_none());
}
