//! Agent skill authoring — `create_skill` / `update_skill` / `delete_skill`,
//! the ownership ACL, and multi-file staging into the execution fork's
//! workspace. Exercises authoring tools end-to-end plus their storage,
//! ownership, and fork-staging building blocks.

use saturn::db::{self, AgentStatus, MessageSender, Skill};
use saturn::skills::run::{spawn_skill_fork, SkillForkParams};
use saturn::skills::{self, ownership};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::Path;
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
    for t in ["create_skill", "fork_skill", "update_skill", "delete_skill"] {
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
    assert!(ownership::can_edit(&pool, &owned, &owner.id, "default")
        .await
        .unwrap());
    assert!(!ownership::can_edit(&pool, &owned, &other.id, "default")
        .await
        .unwrap());

    // Imported skill (no attributed owner) → any agent may edit.
    let imported = skill_with_owner("imported", None);
    assert!(ownership::can_edit(&pool, &imported, &other.id, "default")
        .await
        .unwrap());

    // Owner row vanished entirely → any agent may edit.
    let ghost = skill_with_owner("ghost", Some("no-such-agent"));
    assert!(ownership::can_edit(&pool, &ghost, &other.id, "default")
        .await
        .unwrap());

    // Only Terminated decays: an errored (halted-but-not-gone) owner still
    // holds the lock, so a non-owner stays blocked.
    db::transition_agent_status(&pool, &owner.id, AgentStatus::Idle, AgentStatus::Errored)
        .await
        .unwrap();
    assert!(
        !ownership::can_edit(&pool, &owned, &other.id, "default")
            .await
            .unwrap(),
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
        ownership::can_edit(&pool, &owned, &other.id, "default")
            .await
            .unwrap(),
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
        ..Default::default()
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
    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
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

    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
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

    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
    assert!(
        db::get_skill(&pool, "survivor").await.unwrap().is_some(),
        "_archived content is not live skills — the purge guard must hold"
    );
}

#[tokio::test]
async fn reindex_ignores_incomplete_creates_before_the_empty_root_guard() {
    let pool = test_pool().await;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let staged = format!(".pending.creating-{}", uuid::Uuid::new_v4());
    let staged_dir = root.join(&staged);
    std::fs::create_dir(&staged_dir).unwrap();
    let marker = staged_dir.join("SKILL.md");
    let staged_md =
        skills::storage::render_skill_md(&fm("pending", "not published"), "# Body").unwrap();
    std::fs::write(&marker, &staged_md).unwrap();
    db::upsert_skill(&pool, &skill_with_owner("survivor", None))
        .await
        .unwrap();

    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
    assert!(db::get_skill(&pool, "survivor").await.unwrap().is_some());
    assert!(db::get_skill(&pool, &staged).await.unwrap().is_none());
    assert!(db::get_skill(&pool, "pending").await.unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), staged_md);

    // A genuine skill (including a hand-installed near miss) makes the
    // root non-empty again. Preserve normal indexing and orphan pruning.
    let owner = crate::common::create_test_agent(&pool, "owner", None).await;
    skills::storage::write_skill(
        root,
        "published",
        &fm("published", "live definition"),
        "# Body",
        &skills::models::SaturnSidecar {
            created_by_agent_id: Some(owner.id.clone()),
            ..Default::default()
        },
        false,
    )
    .unwrap();
    let near_miss = ".hand-installed.creating-not-a-uuid";
    let near_dir = root.join(near_miss);
    std::fs::create_dir(&near_dir).unwrap();
    std::fs::write(near_dir.join("SKILL.md"), &staged_md).unwrap();

    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
    let published = db::get_skill(&pool, "published").await.unwrap().unwrap();
    assert_eq!(published.description, "live definition");
    assert_eq!(
        published.created_by_agent_id.as_deref(),
        Some(owner.id.as_str())
    );
    assert!(db::get_skill(&pool, near_miss).await.unwrap().is_some());
    assert!(db::get_skill(&pool, "survivor").await.unwrap().is_none());
    assert!(db::get_skill(&pool, &staged).await.unwrap().is_none());
    assert!(db::get_skill(&pool, "pending").await.unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), staged_md);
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

    skills::index::reindex_skills(&pool, root, "default")
        .await
        .unwrap();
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
        model_tier: None,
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
        model_tier: None,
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
        model_tier: None,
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

struct AuthoringHarness {
    pool: SqlitePool,
    agent_id: String,
    config: saturn::Config,
    resolved_tiers: saturn::config::ResolvedTiers,
    events: broadcast::Sender<saturn::events::SystemEvent>,
    sandbox: saturn::tools::sandbox::SandboxPolicy,
    protected_paths: saturn::tools::protected::ProtectedPaths,
    credential_key: saturn::credentials::CredentialKey,
    mcp: saturn::mcp::McpSupervisor,
    watcher_runtime: saturn::watcher::WatcherRuntime,
    interrupt_map: saturn::InterruptMap,
    sync_parked: saturn::skills::sync_wait::SyncParked,
    integrations: Vec<saturn::db::Integration>,
    mcp_namespace_map: HashMap<String, (String, String)>,
    skills_dir: TempDir,
    workspace_dir: TempDir,
    shared_dir: TempDir,
}

impl AuthoringHarness {
    async fn new() -> Self {
        let pool = test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "author", None).await;
        let skills_dir = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let shared_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(shared_dir.path().join("canvas-skills")).unwrap();
        let (events, _rx) = broadcast::channel(64);
        let mut config = saturn::Config::default();
        config.skills.enabled = true;
        config.skills.dir = skills_dir.path().display().to_string();
        config.workspace.enabled = true;
        let resolved_tiers = config.resolve_tiers().unwrap();
        let credential_key = saturn::credentials::CredentialKey::from_secret(
            "test-credential-key-at-least-32-bytes!",
        );
        let mcp =
            saturn::mcp::McpSupervisor::new(pool.clone(), saturn::mcp::McpSpawnConfig::default());
        Self {
            pool,
            agent_id: agent.id,
            config,
            resolved_tiers,
            events,
            sandbox: saturn::tools::sandbox::SandboxPolicy::default(),
            protected_paths: saturn::tools::protected::ProtectedPaths::default(),
            credential_key,
            mcp,
            watcher_runtime: saturn::watcher::WatcherRuntime::new(),
            interrupt_map: saturn::InterruptMap::default(),
            sync_parked: saturn::skills::sync_wait::new_parked(),
            integrations: Vec::new(),
            mcp_namespace_map: HashMap::new(),
            skills_dir,
            workspace_dir,
            shared_dir,
        }
    }

    fn ctx<'a>(&'a self, shared_dir: &'a Path) -> ToolContext<'a> {
        ToolContext {
            pool: &self.pool,
            agent_id: &self.agent_id,
            config: &self.config.tools,
            workspace: &self.config.workspace,
            limits: &self.config.limits,
            skills: &self.config.skills,
            mcp_config: &self.config.mcp,
            api: &self.config.api,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected_paths,
            uploads_dir: "data/uploads",
            injected_integrations: &self.integrations,
            resolved_tiers: &self.resolved_tiers,
            workspace_dir: Some(self.workspace_dir.path()),
            shared_dir: Some(shared_dir),
            github: None,
            github_config: &self.config.github,
            credential_key: &self.credential_key,
            mcp: &self.mcp,
            demos: Default::default(),
            mcp_namespace_map: &self.mcp_namespace_map,
            ephemeral_parent_id: None,
            is_skill_scout: false,
            interrupt_map: &self.interrupt_map,
            sync_parked: &self.sync_parked,
            watcher_runtime: &self.watcher_runtime,
        }
    }

    async fn call(&self, tool: &str, args: serde_json::Value) -> ToolResult {
        execute_tool(&self.ctx(self.shared_dir.path()), tool, &args).await
    }

    fn body(&self, name: &str) -> String {
        match skills::load::read_and_parse(self.skills_dir.path(), name) {
            Ok(parsed) => parsed.body,
            Err(_) => panic!("failed to read authored skill '{name}'"),
        }
    }
}

fn success(result: ToolResult) -> serde_json::Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("tool failed: {error}"),
        ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary result"),
    }
}

fn error(result: ToolResult) -> String {
    match result {
        ToolResult::Error(error) => error,
        ToolResult::Success(value) => panic!("tool unexpectedly succeeded: {value}"),
        ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary result"),
    }
}

fn fixture_body(bytes: &[u8]) -> &[u8] {
    assert!(bytes.starts_with(b"---\n"));
    let close = bytes
        .windows(5)
        .position(|window| window == b"\n---\n")
        .expect("fixture frontmatter closes");
    &bytes[close + 5..]
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn authoring_body_file_create_update_and_literal_compatibility() {
    let harness = AuthoringHarness::new().await;
    let relative_source = b"---\nname: source\ndescription: ignored\n---\n\n# From file\n";
    std::fs::write(
        harness.workspace_dir.path().join("source.md"),
        relative_source,
    )
    .unwrap();

    let created = success(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "file-backed",
                    "description": "A distinct file-backed authoring fixture.",
                    "body_file": "source.md",
                    "strip_yaml_frontmatter": true,
                    "force": true
                }),
            )
            .await,
    );
    assert_eq!(created["status"], "created");
    assert_eq!(
        harness.body("file-backed").as_bytes(),
        fixture_body(relative_source)
    );

    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({"name": "file-backed", "body": "literal\nbody\n"}),
            )
            .await,
    );
    assert_eq!(harness.body("file-backed"), "literal\nbody\n");

    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({"name": "file-backed", "description": "Metadata only."}),
            )
            .await,
    );
    assert_eq!(harness.body("file-backed"), "literal\nbody\n");

    let absolute = harness.workspace_dir.path().join("absolute.md");
    let unstripped = "---\nsource: nested\n---\nkept exactly\n";
    std::fs::write(&absolute, unstripped).unwrap();
    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({
                    "name": "file-backed",
                    "body_file": absolute,
                }),
            )
            .await,
    );
    assert_eq!(harness.body("file-backed"), unstripped);

    let shared_source = harness
        .shared_dir
        .path()
        .join("canvas-skills/skills/upstream/SKILL.md");
    std::fs::create_dir_all(shared_source.parent().unwrap()).unwrap();
    let shared_bytes = b"---\nname: upstream\ndescription: d\n...\nshared body\n";
    std::fs::write(&shared_source, shared_bytes).unwrap();
    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({
                    "name": "file-backed",
                    "body_file": shared_source,
                    "strip_yaml_frontmatter": true
                }),
            )
            .await,
    );
    let expected = b"shared body\n";
    let stored = harness.body("file-backed");
    assert_eq!(stored.as_bytes(), expected);
    assert_eq!(sha256(stored.as_bytes()), sha256(expected));
    let read = success(
        harness
            .call("read_skill", serde_json::json!({"name": "file-backed"}))
            .await,
    );
    assert_eq!(read["body"].as_str().unwrap().as_bytes(), expected);
    assert_eq!(
        sha256(read["body"].as_str().unwrap().as_bytes()),
        sha256(expected)
    );
}

#[tokio::test]
async fn update_rejects_exact_limit_body_file_without_mutating_disk_or_index() {
    const ONE_MIB: usize = 1024 * 1024;

    let harness = AuthoringHarness::new().await;
    success(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "limit-update",
                    "description": "A fixture for transactional update size validation.",
                    "body": "old body",
                    "force": true
                }),
            )
            .await,
    );
    let skill_dir = skills::storage::skill_dir(harness.skills_dir.path(), "limit-update");
    let before_skill = std::fs::read(skill_dir.join("SKILL.md")).unwrap();
    let before_sidecar = std::fs::read(skill_dir.join("_saturn.yaml")).unwrap();
    let before_index = serde_json::to_value(
        db::get_skill(&harness.pool, "limit-update")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    std::fs::write(
        harness.workspace_dir.path().join("exact-limit.md"),
        vec![b'x'; ONE_MIB],
    )
    .unwrap();

    let error = error(
        harness
            .call(
                "update_skill",
                serde_json::json!({
                    "name": "limit-update",
                    "body_file": "exact-limit.md"
                }),
            )
            .await,
    );
    assert!(error.contains("Skill exceeds"), "{error}");
    assert_eq!(
        std::fs::read(skill_dir.join("SKILL.md")).unwrap(),
        before_skill
    );
    assert_eq!(
        std::fs::read(skill_dir.join("_saturn.yaml")).unwrap(),
        before_sidecar
    );
    let after_index = serde_json::to_value(
        db::get_skill(&harness.pool, "limit-update")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_index, before_index);
}

#[tokio::test]
async fn authoring_crlf_body_file_is_byte_exact_after_create_and_update() {
    let harness = AuthoringHarness::new().await;
    let stripped = b"---\r\nname: source\r\ndescription: ignored\r\n---\r\n# Created\r\n";
    let stripped_path = harness.workspace_dir.path().join("stripped-crlf.md");
    std::fs::write(&stripped_path, stripped).unwrap();

    success(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "crlf-file-backed",
                    "description": "A CRLF body-file fixture.",
                    "body_file": "stripped-crlf.md",
                    "strip_yaml_frontmatter": true,
                    "force": true
                }),
            )
            .await,
    );
    let created_expected = b"# Created\r\n";
    let created = harness.body("crlf-file-backed");
    assert_eq!(sha256(created.as_bytes()), sha256(created_expected));
    let read = success(
        harness
            .call(
                "read_skill",
                serde_json::json!({"name": "crlf-file-backed"}),
            )
            .await,
    );
    assert_eq!(
        sha256(read["body"].as_str().unwrap().as_bytes()),
        sha256(created_expected)
    );

    let unstripped = b"---\r\nsource: nested\r\n---\r\n# Updated\r\n";
    let unstripped_path = harness.workspace_dir.path().join("unstripped-crlf.md");
    std::fs::write(&unstripped_path, unstripped).unwrap();
    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({
                    "name": "crlf-file-backed",
                    "body_file": "unstripped-crlf.md"
                }),
            )
            .await,
    );
    let updated = harness.body("crlf-file-backed");
    assert_eq!(sha256(updated.as_bytes()), sha256(unstripped));
    let read = success(
        harness
            .call(
                "read_skill",
                serde_json::json!({"name": "crlf-file-backed"}),
            )
            .await,
    );
    assert_eq!(
        sha256(read["body"].as_str().unwrap().as_bytes()),
        sha256(unstripped)
    );
}

#[tokio::test]
async fn authoring_exec_enforces_body_source_combinations() {
    let harness = AuthoringHarness::new().await;
    let missing = error(
        harness
            .call(
                "create_skill",
                serde_json::json!({"name": "missing", "description": "Unique."}),
            )
            .await,
    );
    assert!(missing.contains("Exactly one"), "{missing}");

    let both = error(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "both",
                    "description": "Unique both.",
                    "body": "a",
                    "body_file": "b"
                }),
            )
            .await,
    );
    assert!(both.contains("mutually exclusive"), "{both}");

    success(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "updatable",
                    "description": "Unique update fixture.",
                    "body": "old",
                    "force": true
                }),
            )
            .await,
    );
    let both_update = error(
        harness
            .call(
                "update_skill",
                serde_json::json!({
                    "name": "updatable",
                    "body": "a",
                    "body_file": "b"
                }),
            )
            .await,
    );
    assert!(both_update.contains("mutually exclusive"), "{both_update}");
    assert_eq!(harness.body("updatable"), "old");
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
    let source = Path::new("/data/workspace/shared/canvas-skills/skills/parallel-audit/SKILL.md");
    assert!(
        source.is_file(),
        "canonical parallel-audit source is absent"
    );
    let source_bytes = std::fs::read(source).unwrap();
    let expected = fixture_body(&source_bytes);
    let expected_sha = sha256(expected);

    let harness = AuthoringHarness::new().await;
    success(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "parallel-audit",
                    "description": "Canonical synchronization test target.",
                    "body": "stale",
                    "force": true
                }),
            )
            .await,
    );
    let result = execute_tool(
        &harness.ctx(Path::new("/data/workspace/shared")),
        "update_skill",
        &serde_json::json!({
            "name": "parallel-audit",
            "body_file": "/data/workspace/shared/canvas-skills/skills/parallel-audit/SKILL.md",
            "strip_yaml_frontmatter": true
        }),
    )
    .await;
    assert_eq!(success(result)["status"], "updated");

    let stored = harness.body("parallel-audit");
    assert_eq!(stored.as_bytes(), expected);
    assert_eq!(sha256(stored.as_bytes()), expected_sha);

    let read = success(
        harness
            .call("read_skill", serde_json::json!({"name": "parallel-audit"}))
            .await,
    );
    assert_eq!(read["body"].as_str().unwrap().as_bytes(), expected);
    assert_eq!(
        sha256(read["body"].as_str().unwrap().as_bytes()),
        expected_sha
    );
}

#[tokio::test]
async fn create_rejects_exact_limit_body_without_payload_or_archive() {
    const ONE_MIB: usize = 1024 * 1024;

    let harness = AuthoringHarness::new().await;
    std::fs::write(
        harness.workspace_dir.path().join("exact-create-limit.md"),
        vec![b'x'; ONE_MIB],
    )
    .unwrap();

    let result = error(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "limit-create",
                    "description": "A fixture for transactional create size validation.",
                    "body_file": "exact-create-limit.md",
                    "force": true
                }),
            )
            .await,
    );
    assert!(result.contains("Skill exceeds"), "{result}");
    assert!(!skills::storage::skill_dir(harness.skills_dir.path(), "limit-create").exists());
    assert!(db::get_skill(&harness.pool, "limit-create")
        .await
        .unwrap()
        .is_none());
    assert!(
        harness
            .skills_dir
            .path()
            .join("_archived")
            .read_dir()
            .unwrap()
            .next()
            .is_none(),
        "a rejected create must not leave an archived payload"
    );
}

#[tokio::test]
async fn create_write_and_index_failures_leave_no_payload_or_archive() {
    let harness = AuthoringHarness::new().await;

    let write_error = error(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "write-fail",
                    "description": "A fixture that deterministically fails staged supporting file output.",
                    "body": "body",
                    "files": [
                        {"path": "node.md", "content": "first"},
                        {"path": "node.md/child.md", "content": "second"}
                    ],
                    "force": true
                }),
            )
            .await,
    );
    assert!(
        write_error.contains("Failed to write skill"),
        "{write_error}"
    );
    assert!(!skills::storage::skill_dir(harness.skills_dir.path(), "write-fail").exists());
    assert!(db::get_skill(&harness.pool, "write-fail")
        .await
        .unwrap()
        .is_none());

    sqlx::query(
        "CREATE TRIGGER reject_skill_insert BEFORE INSERT ON skills \
         WHEN NEW.name = 'index-fail' BEGIN SELECT RAISE(FAIL, 'injected index failure'); END",
    )
    .execute(&harness.pool)
    .await
    .unwrap();
    let index_error = error(
        harness
            .call(
                "create_skill",
                serde_json::json!({
                    "name": "index-fail",
                    "description": "A fixture for transactional create index rollback.",
                    "body": "body",
                    "force": true
                }),
            )
            .await,
    );
    assert!(
        index_error.contains("Failed to index skill"),
        "{index_error}"
    );
    assert!(!skills::storage::skill_dir(harness.skills_dir.path(), "index-fail").exists());
    assert!(db::get_skill(&harness.pool, "index-fail")
        .await
        .unwrap()
        .is_none());
    assert!(
        harness
            .skills_dir
            .path()
            .join("_archived")
            .read_dir()
            .unwrap()
            .next()
            .is_none(),
        "failed creates must not consume archive storage"
    );
    sqlx::query("DROP TRIGGER reject_skill_insert")
        .execute(&harness.pool)
        .await
        .unwrap();

    assert_eq!(
        success(
            harness
                .call(
                    "create_skill",
                    serde_json::json!({
                        "name": "index-fail",
                        "description": "A fixture for transactional create index rollback.",
                        "body": "body",
                        "force": true
                    }),
                )
                .await,
        )["status"],
        "created"
    );
}

#[tokio::test]
async fn fork_skill_gives_the_caller_an_attached_copy_it_can_edit() {
    let harness = AuthoringHarness::new().await;
    let owner = crate::common::create_test_agent(&harness.pool, "owner", None).await;
    let root = harness.skills_dir.path();
    skills::storage::ensure_root(root).unwrap();
    let frontmatter = fm("team-guide", "The team's review procedure.");
    let sidecar = skills::models::SaturnSidecar {
        created_by_agent_id: Some(owner.id.clone()),
        created_at: 1,
        updated_at: 1,
        ..Default::default()
    };
    skills::storage::write_skill(
        root,
        "team-guide",
        &frontmatter,
        "theirs\n",
        &sidecar,
        false,
    )
    .unwrap();
    let row =
        skills::index::skill_row_from_parts("team-guide", &frontmatter, &sidecar, "team-guide", 1);
    assert!(db::claim_skill(&harness.pool, &row, "default")
        .await
        .unwrap());
    db::attach_skill(
        &harness.pool,
        &harness.agent_id,
        "team-guide",
        db::AttachedBy::User,
        1,
    )
    .await
    .unwrap();
    let denied = harness
        .call(
            "update_skill",
            serde_json::json!({"name": "team-guide", "body": "mine\n"}),
        )
        .await;
    assert!(matches!(denied, ToolResult::Error(_)));

    let forked = success(
        harness
            .call(
                "fork_skill",
                serde_json::json!({"source": "team-guide", "name": "my-guide"}),
            )
            .await,
    );

    assert_eq!(forked["status"], "forked");
    assert_eq!(forked["attached"], true);
    let copy = db::get_skill(&harness.pool, "my-guide")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        copy.created_by_agent_id.as_deref(),
        Some(harness.agent_id.as_str())
    );
    let attached: Vec<String> = db::list_attached_skills(&harness.pool, &harness.agent_id)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.skill.name)
        .collect();
    assert_eq!(attached, ["my-guide", "team-guide"]);
    success(
        harness
            .call(
                "update_skill",
                serde_json::json!({"name": "my-guide", "body": "mine\n"}),
            )
            .await,
    );
    assert_eq!(harness.body("my-guide"), "mine\n");
    assert_eq!(harness.body("team-guide"), "theirs\n");

    let again = harness
        .call(
            "fork_skill",
            serde_json::json!({"source": "team-guide", "name": "my-guide"}),
        )
        .await;
    assert!(matches!(&again, ToolResult::Error(e) if e.contains("already exists")));
}

#[tokio::test]
async fn skill_fork_callback_retains_provenance_without_reclassifying_literal_questions() {
    let pool = test_pool().await;
    let host = db::create_agent(&pool, "Atlas", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let root = TempDir::new().unwrap();
    let (events, _) = broadcast::channel(16);
    for asker in [
        MessageSender::Agent(host.id.clone()),
        MessageSender::User("user".into()),
    ] {
        let (_, callback) = spawn_skill_fork(
            &pool,
            &events,
            SkillForkParams {
                skill_name: "review-build",
                rendered_body: "Review the build.",
                allowed_tools: &[],
                asker,
                caller_label: host.id.clone(),
                parent_agent_id: &host.id,
                snapshot: None,
                model: None,
                model_tier: None,
                workstream: None,
                callback_ping_interval: 60,
                skills_dir: root.path().to_str().unwrap(),
                workspace_root: None,
                bash_user: None,
            },
        )
        .await
        .map_err(|error| error.message().to_owned())
        .unwrap();
        let rows = db::get_asked_questions_for_agent(&pool, &host.id, 50, 0)
            .await
            .unwrap();
        let persisted = rows.iter().find(|row| row.id == callback.id).unwrap();
        assert_eq!(persisted.skill_name.as_deref(), Some("review-build"));
        assert_eq!(
            serde_json::to_value(persisted).unwrap()["skill_name"],
            "review-build"
        );
    }
    let ordinary = db::create_callback(
        &pool,
        &MessageSender::Agent(host.id.clone()),
        Some(&host.id),
        60,
        None,
        Some("skill:review-build"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let ordinary = db::get_callback(&pool, &ordinary.id)
        .await
        .unwrap()
        .unwrap();
    assert!(ordinary.skill_name.is_none());
}
