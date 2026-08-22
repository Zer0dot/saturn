//! Agent skill authoring — `create_skill` / `update_skill` / `delete_skill`,
//! the ownership ACL, and multi-file staging into the execution fork's
//! workspace. Tools needing a full `ToolContext` are exercised through their
//! load-bearing building blocks instead: the ownership helper, storage/index
//! round-trip, and `spawn_skill_fork` (the real shared path the tools call).

use saturn::db::{self, AgentStatus, MessageSender, Skill};
use saturn::skills::run::{spawn_skill_fork, SkillForkParams};
use saturn::skills::{self, ownership};
use tempfile::TempDir;
use tokio::sync::broadcast;

use crate::common::test_pool;

fn fm(name: &str, desc: &str) -> skills::models::Frontmatter {
    skills::models::Frontmatter {
        name: Some(name.to_string()),
        description: Some(desc.to_string()),
        ..Default::default()
    }
}

/// Concatenate the text parts of a seeded history message — used to assert the
/// fork's seed system row carries the expected supporting-files note.
fn seed_text(msg: &genai::chat::ChatMessage) -> String {
    use genai::chat::ContentPart;
    msg.content
        .parts()
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn skill_with_owner(name: &str, owner: Option<&str>) -> Skill {
    Skill {
        name: name.to_string(),
        description: "d".into(),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: name.to_string(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: owner.map(String::from),
        created_at: 0,
        updated_at: 0,
        last_used_at: None,
    }
}

#[test]
fn authoring_tools_registered_and_ephemeral_gated() {
    let names = saturn::tools::builtin_tool_names();
    let defs = saturn::tools::get_tool_definitions();
    for t in ["create_skill", "update_skill", "delete_skill"] {
        assert!(names.contains(&t), "{t} must be in builtin_tool_names()");
        assert!(
            defs.iter().any(|d| d.name.as_str() == t),
            "{t} must be in get_tool_definitions()"
        );
        // Authoring mutates canvas state — forks must not call these.
        assert!(
            saturn::tools::is_ephemeral_disabled(t),
            "{t} must be on the ephemeral deny-list"
        );
    }
}

#[tokio::test]
async fn ownership_acl_owner_nonowner_decay_and_imported() {
    let pool = test_pool().await;
    let owner = crate::common::create_test_agent(&pool, "owner", None).await;
    let other = crate::common::create_test_agent(&pool, "other", None).await;

    let owned = skill_with_owner("owned", Some(&owner.id));

    // Owner may edit; a non-owner may NOT while the owner is alive.
    assert!(ownership::can_edit(&pool, &owned, &owner.id).await.unwrap());
    assert!(!ownership::can_edit(&pool, &owned, &other.id).await.unwrap());

    // Imported skill (no attributed owner) → any agent may edit.
    let imported = skill_with_owner("imported", None);
    assert!(ownership::can_edit(&pool, &imported, &other.id)
        .await
        .unwrap());

    // Owner row vanished entirely → any agent may edit.
    let ghost = skill_with_owner("ghost", Some("no-such-agent"));
    assert!(ownership::can_edit(&pool, &ghost, &other.id).await.unwrap());

    // Only Terminated decays: an errored (halted-but-not-gone) owner still
    // holds the lock, so a non-owner stays blocked.
    db::transition_agent_status(&pool, &owner.id, AgentStatus::Idle, AgentStatus::Errored)
        .await
        .unwrap();
    assert!(
        !ownership::can_edit(&pool, &owned, &other.id).await.unwrap(),
        "an errored (non-terminated) owner still holds the edit lock"
    );

    // Decay: once the owner is terminated, the lock releases.
    db::transition_agent_status(
        &pool,
        &owner.id,
        AgentStatus::Errored,
        AgentStatus::Terminated,
    )
    .await
    .unwrap();
    assert!(
        ownership::can_edit(&pool, &owned, &other.id).await.unwrap(),
        "a terminated owner releases the edit lock"
    );
}

#[tokio::test]
async fn authored_skill_attributes_creator_and_survives_reindex() {
    let pool = test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "author", None).await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();

    let frontmatter = fm("release-notes", "Generate release notes from a diff.");
    let now = 1_000;
    let sidecar = skills::models::SaturnSidecar {
        created_by_agent_id: Some(agent.id.clone()),
        created_at: now,
        updated_at: now,
    };
    skills::storage::write_skill(
        root,
        "release-notes",
        &frontmatter,
        "# body\n",
        &sidecar,
        false,
    )
    .unwrap();
    let row = skills::index::skill_row_from_parts(
        "release-notes",
        &frontmatter,
        &sidecar,
        "release-notes",
        now,
    );
    db::upsert_skill(&pool, &row).await.unwrap();

    let got = db::get_skill(&pool, "release-notes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.created_by_agent_id.as_deref(), Some(agent.id.as_str()));

    // Simulate a process restart: drop the index, rebuild it from disk. The
    // sidecar on disk carries attribution, so the reindexed row keeps it.
    db::delete_skill(&pool, "release-notes").await.unwrap();
    skills::index::reindex_skills(&pool, root).await.unwrap();
    let reindexed = db::get_skill(&pool, "release-notes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reindexed.created_by_agent_id.as_deref(),
        Some(agent.id.as_str()),
        "attribution survives a reindex (read back from _saturn.yaml)"
    );
}

#[test]
fn soft_delete_if_present_archives_then_reports_ghost() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();
    skills::storage::write_skill(
        root,
        "gone",
        &fm("gone", "d"),
        "# b\n",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();

    let moved = skills::storage::soft_delete_skill_if_present(root, "gone").unwrap();
    assert!(moved.is_some());
    assert!(!root.join("gone").exists());
    assert!(
        skills::storage::soft_delete_skill_if_present(root, "gone")
            .unwrap()
            .is_none(),
        "a ghost (no files) is Ok(None), not an error — deletes must proceed"
    );
}

#[tokio::test]
async fn reindex_keeps_index_rows_when_skills_dir_is_empty() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();

    db::upsert_skill(&pool, &skill_with_owner("survivor", None))
        .await
        .unwrap();

    skills::index::reindex_skills(&pool, root).await.unwrap();
    assert!(
        db::get_skill(&pool, "survivor").await.unwrap().is_some(),
        "an empty skills dir must not mass-purge the index"
    );
}

#[tokio::test]
async fn reindex_archived_only_dir_counts_as_empty_and_keeps_rows() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();
    let archived = root.join("_archived").join("old-20260101-abcd");
    std::fs::create_dir_all(&archived).unwrap();
    std::fs::write(archived.join("SKILL.md"), "---\nname: old\n---\n").unwrap();

    db::upsert_skill(&pool, &skill_with_owner("survivor", None))
        .await
        .unwrap();

    skills::index::reindex_skills(&pool, root).await.unwrap();
    assert!(
        db::get_skill(&pool, "survivor").await.unwrap().is_some(),
        "_archived content is not live skills — the purge guard must hold"
    );
}

#[tokio::test]
async fn reindex_still_drops_orphan_rows_when_dir_is_nonempty() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();

    skills::storage::write_skill(
        root,
        "on-disk",
        &fm("on-disk", "still on disk"),
        "# body\n",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();
    db::upsert_skill(&pool, &skill_with_owner("on-disk", None))
        .await
        .unwrap();
    db::upsert_skill(&pool, &skill_with_owner("ghost", None))
        .await
        .unwrap();

    skills::index::reindex_skills(&pool, root).await.unwrap();
    assert!(db::get_skill(&pool, "on-disk").await.unwrap().is_some());
    assert!(
        db::get_skill(&pool, "ghost").await.unwrap().is_none(),
        "orphan rows still purge when the dir has skills"
    );
}

#[tokio::test]
async fn skill_fork_stages_supporting_files_into_workspace() {
    let pool = test_pool().await;
    let host = crate::common::create_test_agent(&pool, "host", None).await;

    let skills_tmp = TempDir::new().unwrap();
    let sroot = skills_tmp.path();
    skills::storage::ensure_root(sroot).unwrap();
    let frontmatter = fm("with-files", "A skill that references a file.");
    skills::storage::write_skill(
        sroot,
        "with-files",
        &frontmatter,
        "See reference.md.",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();
    skills::storage::write_supporting_file(sroot, "with-files", "reference.md", b"REF CONTENT")
        .unwrap();
    // A nested supporting file — locks subpath preservation + containment.
    skills::storage::write_supporting_file(sroot, "with-files", "examples/note.md", b"NESTED")
        .unwrap();

    let ws_tmp = TempDir::new().unwrap();
    let (events, _rx) = broadcast::channel(16);

    let params = SkillForkParams {
        skill_name: "with-files",
        rendered_body: "See reference.md.",
        allowed_tools: &[],
        asker: MessageSender::System,
        caller_label: "test".into(),
        parent_agent_id: &host.id,
        snapshot: None,
        model: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir: sroot.to_str().unwrap(),
        workspace_root: Some(ws_tmp.path().to_str().unwrap()),
        bash_user: None,
    };
    let (fork, _cb) = spawn_skill_fork(&pool, &events, params)
        .await
        .map_err(|e| e.message().to_string())
        .unwrap();

    let skill_root = ws_tmp.path().join("agents").join(&fork.id).join("skill");
    let staged = skill_root.join("reference.md");
    assert!(
        staged.exists(),
        "supporting file must be staged under the fork's ./skill/ dir"
    );
    assert_eq!(std::fs::read(&staged).unwrap(), b"REF CONTENT");
    // Nested path preserved AND contained under skill/.
    let nested = skill_root.join("examples").join("note.md");
    assert!(
        nested.exists(),
        "nested supporting file must keep its subpath"
    );
    assert_eq!(std::fs::read(&nested).unwrap(), b"NESTED");

    // The fork sees exactly its seeded procedure row (isolated, snapshot=None),
    // and that row tells it where the staged files live.
    let hist = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(hist.len(), 1);
    assert!(
        seed_text(&hist[0]).contains("./skill/"),
        "seed must point the fork at the staged ./skill/ files"
    );
}

#[tokio::test]
async fn skill_fork_with_files_but_workspace_off_degrades() {
    // Workspace off (workspace_root: None): a multi-file skill can't stage its
    // files, so the fork spawns anyway but the seed says they're unavailable.
    let pool = test_pool().await;
    let host = crate::common::create_test_agent(&pool, "host", None).await;

    let skills_tmp = TempDir::new().unwrap();
    let sroot = skills_tmp.path();
    skills::storage::ensure_root(sroot).unwrap();
    let frontmatter = fm("offline-files", "A skill with a file but no workspace.");
    skills::storage::write_skill(
        sroot,
        "offline-files",
        &frontmatter,
        "See reference.md.",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();
    skills::storage::write_supporting_file(sroot, "offline-files", "reference.md", b"REF").unwrap();

    let (events, _rx) = broadcast::channel(16);
    let params = SkillForkParams {
        skill_name: "offline-files",
        rendered_body: "See reference.md.",
        allowed_tools: &[],
        asker: MessageSender::System,
        caller_label: "test".into(),
        parent_agent_id: &host.id,
        snapshot: None,
        model: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir: sroot.to_str().unwrap(),
        workspace_root: None, // <- isolation disabled
        bash_user: None,
    };
    let (fork, _cb) = spawn_skill_fork(&pool, &events, params)
        .await
        .map_err(|e| e.message().to_string())
        .unwrap();

    let hist = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert_eq!(hist.len(), 1);
    assert!(
        seed_text(&hist[0]).contains("could not be staged"),
        "seed must tell the fork its files are unavailable when workspace is off"
    );
}

#[tokio::test]
async fn skill_fork_without_files_creates_no_skill_dir() {
    let pool = test_pool().await;
    let host = crate::common::create_test_agent(&pool, "host", None).await;

    let skills_tmp = TempDir::new().unwrap();
    let sroot = skills_tmp.path();
    skills::storage::ensure_root(sroot).unwrap();
    let frontmatter = fm("no-files", "A skill with no supporting files.");
    skills::storage::write_skill(
        sroot,
        "no-files",
        &frontmatter,
        "body",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();

    let ws_tmp = TempDir::new().unwrap();
    let (events, _rx) = broadcast::channel(16);
    let params = SkillForkParams {
        skill_name: "no-files",
        rendered_body: "body",
        allowed_tools: &[],
        asker: MessageSender::System,
        caller_label: "test".into(),
        parent_agent_id: &host.id,
        snapshot: None,
        model: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir: sroot.to_str().unwrap(),
        workspace_root: Some(ws_tmp.path().to_str().unwrap()),
        bash_user: None,
    };
    let (fork, _cb) = spawn_skill_fork(&pool, &events, params)
        .await
        .map_err(|e| e.message().to_string())
        .unwrap();

    let skill_dir = ws_tmp.path().join("agents").join(&fork.id).join("skill");
    assert!(
        !skill_dir.exists(),
        "no supporting files → no ./skill/ dir staged"
    );
}

#[tokio::test]
async fn delete_flow_archives_dir_and_drops_index_row() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    skills::storage::ensure_root(root).unwrap();

    let frontmatter = fm("doomed", "A skill to delete.");
    let sidecar = skills::models::SaturnSidecar::default();
    skills::storage::write_skill(root, "doomed", &frontmatter, "body", &sidecar, false).unwrap();
    let row = skills::index::skill_row_from_parts("doomed", &frontmatter, &sidecar, "doomed", 1);
    db::upsert_skill(&pool, &row).await.unwrap();

    // delete_skill's contract: disk move BEFORE index drop.
    skills::storage::soft_delete_skill(root, "doomed").unwrap();
    db::delete_skill(&pool, "doomed").await.unwrap();

    assert!(db::get_skill(&pool, "doomed").await.unwrap().is_none());
    assert!(!skills::storage::skill_dir(root, "doomed").exists());
    assert!(
        root.join("_archived").read_dir().unwrap().next().is_some(),
        "archived copy must remain under _archived/"
    );
}
