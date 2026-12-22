//! Skill REST surface: Anthropic Skills format compat, CRUD, tar import and
//! export, list/detail associations, and the user `use_skill` contract.

use crate::common::{
    agent_row, create_test_agent, exec, fork, get_req, say, wait_until, Api, Reply, WAIT_DEADLINE,
};
use crate::support::{fm, post_multipart, rest, row, write};
use axum::http::StatusCode;
use base64::Engine;
use genai::chat::ChatRole;
use saturn::db;
use saturn::skills::{self, models::SaturnSidecar, ownership, storage};
use serde_json::{json, Value};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

/// Byte-for-byte Anthropic skill fixture; locks real-world parse compat.
const ANTHROPIC_STYLE_SKILL_MD: &str = "---\n\
name: release-notes\n\
description: Generate user-facing release notes from a git diff.\n\
when_to_use: When the user asks for release notes or to summarize changes for a release.\n\
allowed-tools:\n  - Bash\n  - Read\n\
argument-hint: \"[diff-source]\"\n\
---\n\n\
# Release notes\n\n\
Read `$ARGUMENTS` and group changes into Features / Fixes / Breaking.\n";

async fn create(api: &Api, skill: Value) {
    api.post("/api/v1/skills", skill)
        .await
        .is(StatusCode::CREATED);
}

async fn import(api: &Api, archive: &[u8]) -> Reply {
    let part = ("archive", Some("x.tar.gz"), archive);
    post_multipart(api, "/api/v1/skills/import", &[part]).await
}

async fn use_skill(api: &Api, host: &str, request: Value) -> Reply {
    let uri = format!("/api/v1/agents/{host}/use_skill");
    api.post(&uri, request).await
}

/// `.tar.gz` of a valid skill `name` plus the given supporting files.
fn tarball(name: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let src = TempDir::new().unwrap();
    write(src.path(), name, "ok", "body");
    for (rel, content) in files {
        let dst = src.path().join(name).join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(dst, content).unwrap();
    }
    storage::pack_tar_gz(src.path(), name).unwrap()
}

#[test]
fn parses_anthropic_style_skill_md() {
    let parsed = skills::parse_skill_md(ANTHROPIC_STYLE_SKILL_MD).unwrap();
    let frontmatter = &parsed.frontmatter;
    assert_eq!(frontmatter.name.as_deref(), Some("release-notes"));
    let description = frontmatter.description.as_deref().unwrap();
    assert!(description.contains("release notes"));
    let tools = skills::parser::coerce_string_list(&frontmatter.allowed_tools);
    assert_eq!(tools, vec!["Bash", "Read"]);
    assert_eq!(frontmatter.argument_hint.as_deref(), Some("[diff-source]"));
    skills::validate_frontmatter(frontmatter, Some("release-notes")).unwrap();
}

#[tokio::test]
async fn crud_creates_lists_reads_updates_and_archives() {
    let (dir, api, pool) = rest(|_| {}).await;
    let sample = base64::engine::general_purpose::STANDARD.encode(b"example content");
    create(
        &api,
        json!({
            "name": "release-notes",
            "description": "Generate release notes.",
            "body": "# Steps\n1. Read diff\n2. Group changes\nBODY-MARKER\n",
            "allowed_tools": ["Bash", "Read"],
            "when_to_use": "When the user asks for release notes.",
            "files": [{ "path": "examples/sample.md", "content_base64": sample }],
        }),
    )
    .await;
    let list = api.get("/api/v1/skills").await.ok();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "release-notes");

    let uri = "/api/v1/skills/release-notes";
    let detail = api.get(uri).await.ok();
    assert_eq!(detail["name"], "release-notes");
    assert!(detail["body"].as_str().unwrap().contains("BODY-MARKER"));
    assert_eq!(detail["frontmatter"]["name"], "release-notes");
    let files = detail["files"].as_array().unwrap();
    assert!(files.iter().any(|f| f["path"] == "examples/sample.md"));

    // 400 (validator) or 404 (canonicalize can't escape root); never 200.
    let traversal = format!("{uri}/files/..%2F..%2Fetc%2Fpasswd");
    let status = api.get(&traversal).await.status;
    assert!(
        matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND),
        "expected 400 or 404, got {status}"
    );

    api.put(uri, json!({"description": "v2", "body": "BODY2"}))
        .await
        .ok();
    let detail = api.get(uri).await.ok();
    assert_eq!(detail["description"], "v2");
    assert!(detail["body"].as_str().unwrap().contains("BODY2"));

    api.delete(uri).await.is(StatusCode::NO_CONTENT);
    assert!(db::get_skill(&pool, "release-notes")
        .await
        .unwrap()
        .is_none());
    assert!(!dir.path().join("release-notes").exists());
    let mut archived = std::fs::read_dir(dir.path().join("_archived")).unwrap();
    assert!(archived.any(|e| {
        let name = e.unwrap().file_name();
        name.to_string_lossy().starts_with("release-notes-")
    }));
}

#[tokio::test]
async fn delete_drops_ghost_row_when_files_are_gone() {
    let (dir, api, pool) = rest(|_| {}).await;
    create(
        &api,
        json!({"name": "foo", "description": "d", "body": "b"}),
    )
    .await;
    std::fs::remove_dir_all(dir.path().join("foo")).unwrap();

    let reply = api.delete("/api/v1/skills/foo").await;
    assert_eq!(
        reply.status,
        StatusCode::NO_CONTENT,
        "a ghost row (files lost out-of-band) must still be deletable"
    );
    assert!(db::get_skill(&pool, "foo").await.unwrap().is_none());
}

#[tokio::test]
async fn post_skills_rejects_invalid_name() {
    let (_dir, api, _pool) = rest(|_| {}).await;
    let skill = json!({"name": "Bad_Name", "description": "x", "body": "y"});
    let reply = api.post("/api/v1/skills", skill).await;
    reply.code(StatusCode::BAD_REQUEST, "invalid_name");
}

#[tokio::test]
async fn enabled_false_returns_503() {
    let (_dir, api, _pool) = rest(|config| config.skills.enabled = false).await;
    let reply = api.get("/api/v1/skills").await;
    reply.is(StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn import_tarball_round_trips_through_export() {
    let (_dir, source, _pool) = rest(|_| {}).await;
    let skill = json!({"name": "exported", "description": "round-trip", "body": "hello"});
    create(&source, skill).await;
    let export = get_req("/api/v1/skills/exported/export", &source.cookie);
    let response = source.app.clone().oneshot(export).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!bytes.is_empty());

    let (_dir, target, _pool) = rest(|_| {}).await;
    let reply = import(&target, &bytes).await;
    assert_eq!(reply.status, StatusCode::CREATED, "import must succeed");
    let detail = target.get("/api/v1/skills/exported").await.ok();
    assert_eq!(detail["name"], "exported");
    assert!(detail["body"].as_str().unwrap().contains("hello"));
}

#[tokio::test]
async fn import_tarball_enforces_extension_allowlist_and_name_rule() {
    let (_dir, api, _pool) = rest(|_| {}).await;
    let fork_bomb: &[u8] = b"#!/bin/sh\n:(){ :|:& };:\n";
    for (name, files, why) in [
        (
            "eviltar",
            vec![("pwn.sh", fork_bomb)],
            "a disallowed file type",
        ),
        ("Bad_Name", vec![], "an invalid skill name"),
    ] {
        let reply = import(&api, &tarball(name, &files)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{why}");
        let detail = api.get(&format!("/api/v1/skills/{name}")).await;
        assert_eq!(
            detail.status,
            StatusCode::NOT_FOUND,
            "{why}: a rejected import must not leave an indexed skill"
        );
    }
}

#[tokio::test]
async fn import_serializes_with_rest_create_without_ghosts_or_partial_files() {
    let (dir, api, pool) = rest(|_| {}).await;
    let archive = tarball("lock-race", &[("examples/import.md", b"import")]);

    let lock = storage::skill_lock(dir.path(), "lock-race");
    let guard = lock.lock().await;
    let idle = Arc::strong_count(&lock);
    let importer = api.clone();
    let importing = tokio::spawn(async move { import(&importer, &archive).await.status });
    // The import holds its own handle on the lock once it waits for it.
    wait_until("import waits for the skill lock", WAIT_DEADLINE, || {
        let waiting = Arc::strong_count(&lock) > idle;
        async move { waiting }
    })
    .await;
    assert!(
        !importing.is_finished(),
        "import must wait for the shared per-skill mutation lock"
    );

    let creator = api.clone();
    let creating = tokio::spawn(async move {
        let skill = json!({
            "name": "lock-race",
            "description": "REST competitor",
            "body": "REST competitor body"
        });
        creator.post("/api/v1/skills", skill).await.status
    });

    drop(guard);
    assert_eq!(importing.await.unwrap(), StatusCode::CREATED);
    assert_eq!(creating.await.unwrap(), StatusCode::CONFLICT);
    assert_eq!(db::list_skills(&pool).await.unwrap().len(), 1);

    let detail = api.get("/api/v1/skills/lock-race").await.ok();
    assert_eq!(detail["body"], "body");
    let files = detail["files"].as_array().unwrap();
    assert!(files
        .iter()
        .any(|file| { file["path"] == "examples/import.md" && file["size_bytes"] == 6 }));
    assert!(std::fs::read_dir(dir.path()).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        !name.to_string_lossy().starts_with(".lock-race.creating-")
    }));
}

#[tokio::test]
async fn oversized_multipart_import_leaves_no_archived_or_ghost_skill() {
    let (dir, api, pool) = rest(|config| config.skills.max_skill_size_bytes = 1).await;
    let skill: &[u8] = b"---\nname: too-big\ndescription: d\n---\nbody";
    let part = ("SKILL.md", Some("SKILL.md"), skill);
    let reply = post_multipart(&api, "/api/v1/skills/import", &[part]).await;
    reply.is(StatusCode::PAYLOAD_TOO_LARGE);
    assert!(db::get_skill(&pool, "too-big").await.unwrap().is_none());
    assert!(!dir.path().join("too-big").exists());
    let mut archived = dir.path().join("_archived").read_dir().unwrap();
    assert!(archived.next().is_none());
}

#[tokio::test]
async fn user_invocation_gates_by_flag_mode_inputs_and_file() {
    let (dir, api, pool) = rest(|_| {}).await;
    for skill in [
        json!({
            "name": "reviewer", "description": "Review the diff.", "body": "Review it.",
            "disable_model_invocation": true
        }),
        json!({
            "name": "model-only", "description": "agents only", "body": "x",
            "user_invocable": false
        }),
        json!({"name": "write-memory", "description": "d", "body": "Write $title with $content"}),
        json!({"name": "blob", "description": "d", "body": "Read $ARGUMENTS"}),
        json!({"name": "tidy", "description": "d", "body": "Just tidy up."}),
    ] {
        create(&api, skill).await;
    }
    // Desynced index: the DB row claims a hint, SKILL.md on disk is argless.
    write(dir.path(), "desync", "d", "Just tidy up.");
    let stale = db::Skill {
        argument_hint: Some("[stale-hint]".into()),
        ..row("desync", "d")
    };
    db::upsert_skill(&pool, &stale).await.unwrap();
    let host = create_test_agent(&pool, "host", None).await.id;

    let zero_match = json!({
        "name": "write-memory",
        "inputs": {"target_file": "f", "instruction": "i"}
    });
    let reply = use_skill(&api, &host, zero_match).await;
    let body = reply.code(StatusCode::BAD_REQUEST, "unmatched_inputs");
    let message = body["error"].as_str().unwrap();
    assert!(
        message.contains("$title, $content"),
        "must list body placeholders"
    );
    assert!(message.contains("target_file"), "must list supplied keys");

    for (request, status, code, why) in [
        (
            json!({"name": "reviewer"}),
            StatusCode::CREATED,
            None,
            "disable_model_invocation stays runnable by a user",
        ),
        (
            json!({"name": "model-only"}),
            StatusCode::FORBIDDEN,
            Some("user_invocation_disabled"),
            "user_invocable: false refuses users",
        ),
        (
            json!({"name": "tidy", "mode": "inline"}),
            StatusCode::BAD_REQUEST,
            Some("invalid_mode"),
            "inline is not a user mode",
        ),
        (
            json!({"name": "write-memory", "inputs": {"title": "t", "extra": "x"}}),
            StatusCode::CREATED,
            None,
            "one matching key plus extras passes",
        ),
        (
            json!({"name": "blob", "inputs": {"whatever": 1}}),
            StatusCode::CREATED,
            None,
            "a $ARGUMENTS body accepts arbitrary keys",
        ),
        (
            json!({"name": "write-memory"}),
            StatusCode::BAD_REQUEST,
            Some("missing_inputs"),
            "omitted inputs never run a fork with literal $slots",
        ),
        (
            json!({"name": "write-memory", "inputs": ""}),
            StatusCode::BAD_REQUEST,
            Some("missing_inputs"),
            "a blank string carries no payload",
        ),
        (
            json!({"name": "write-memory", "inputs": "payload"}),
            StatusCode::BAD_REQUEST,
            Some("unmatched_inputs"),
            "a bare value only fills $ARGUMENTS, which this body lacks",
        ),
        (
            json!({"name": "tidy", "inputs": {"stray": 1}}),
            StatusCode::CREATED,
            None,
            "an argless skill ignores inputs",
        ),
        (
            json!({"name": "desync"}),
            StatusCode::CREATED,
            None,
            "the input gate follows the file, not a stale DB hint",
        ),
        (
            json!({"name": "nope"}),
            StatusCode::NOT_FOUND,
            None,
            "unknown skill",
        ),
    ] {
        let host = create_test_agent(&pool, why, None).await.id;
        let reply = use_skill(&api, &host, request).await;
        assert_eq!(reply.status, status, "{why}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{why}");
        }
        if status == StatusCode::CREATED {
            assert!(reply.body["callback_id"].is_string(), "{why}");
            let fork = agent_row(&pool, reply.body["fork_id"].as_str().unwrap()).await;
            assert_eq!(
                fork.ephemeral_parent_id.as_deref(),
                Some(host.as_str()),
                "{why}"
            );
        }
    }
}

#[tokio::test]
async fn user_invocation_defaults_to_contextual_isolated_still_selectable() {
    let (_dir, api, pool) = rest(|_| {}).await;
    let body = "Summarize the conversation above.";
    create(
        &api,
        json!({"name": "summary", "description": "d", "body": body}),
    )
    .await;
    let host = create_test_agent(&pool, "host", None).await.id;
    for turn in ["turn-1", "turn-2"] {
        say(&pool, &host, ChatRole::Assistant, turn).await;
    }

    for (request, inherited, why) in [
        (
            json!({"name": "summary"}),
            2,
            "the default (contextual) fork inherits the host's 2 turns",
        ),
        (
            json!({"name": "summary", "mode": "isolated"}),
            0,
            "an isolated fork inherits nothing",
        ),
    ] {
        let reply = use_skill(&api, &host, request).await;
        let fork_id = reply.is(StatusCode::CREATED)["fork_id"].clone();
        let history = db::get_history_messages(&pool, fork_id.as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(history.len(), inherited + 1, "{why}, plus its seed row");
        let seed = history.last().unwrap();
        assert_eq!(seed.role, ChatRole::System, "{why}: the seed sorts last");
        let host_history = db::get_history_messages(&pool, &host).await.unwrap();
        assert_eq!(host_history.len(), 2, "{why}: host history is untouched");
    }
}

#[tokio::test]
async fn list_and_detail_keep_terminated_associations_and_fail_loudly() {
    let (_dir, api, pool) = rest(|_| {}).await;
    create(
        &api,
        json!({
            "name": "metadata-proof", "description": "proof", "body": "Shared instructions",
            "when_to_use": "During proof", "argument_hint": "source"
        }),
    )
    .await;
    let agent = create_test_agent(&pool, "metadata agent", None).await.id;
    db::attach_skill(&pool, &agent, "metadata-proof", db::AttachedBy::User, 100)
        .await
        .unwrap();
    db::bump_skill_usage(&pool, &agent, "metadata-proof", 200)
        .await
        .unwrap();
    db::force_terminate_agent(&pool, &agent).await.unwrap();
    for path in ["/api/v1/skills", "/api/v1/skills/metadata-proof"] {
        let body = api.get(path).await.ok();
        let item = if body.is_array() { &body[0] } else { &body };
        let association = &item["associations"][0];
        assert_eq!(item["when_to_use"], "During proof", "{path}");
        assert_eq!(association["agent_id"], agent, "{path}");
        assert_eq!(association["attached_by"], "user", "{path}");
        assert_eq!(association["use_count"], 1, "{path}");
        assert_eq!(association["last_used_at"], 200, "{path}");
    }

    // A failed association read must not claim empty membership, even for an
    // empty catalog; the raw sqlx error (tables, SQL) belongs in the log only.
    let (_empty_dir, empty, empty_pool) = rest(|_| {}).await;
    for (api, pool) in [(&empty, &empty_pool), (&api, &pool)] {
        exec(pool, "DROP TABLE agent_skills", &[]).await;
        let reply = api.get("/api/v1/skills").await;
        let body = reply.code(StatusCode::INTERNAL_SERVER_ERROR, "db_error");
        assert_eq!(body["error"], "Internal database error");
    }
}

#[tokio::test]
async fn human_rewrites_scout_skill_and_subsequent_invocation_uses_saved_body() {
    let (dir, api, pool) = rest(|config| config.workspace.enabled = false).await;
    let host = create_test_agent(&pool, "Host", None).await;
    let foreign = create_test_agent(&pool, "Other writer", None).await;
    let scout = fork(&pool, "Scout", &host, None).await;
    db::mark_skill_scout(&pool, &scout.id).await.unwrap();
    let frontmatter = fm("scout-guidance", "Generated guidance");
    let sidecar = SaturnSidecar {
        created_by_agent_id: Some(scout.id.clone()),
        created_at: 1,
        updated_at: 1,
        ..Default::default()
    };
    let name = "scout-guidance";
    let original = "Original Scout procedure";
    storage::write_skill(dir.path(), name, &frontmatter, original, &sidecar, false).unwrap();
    let indexed = skills::index::skill_row_from_parts(name, &frontmatter, &sidecar, name, 1);
    db::upsert_skill(&pool, &indexed).await.unwrap();
    let foreign_can_edit = async |skill: &db::Skill| {
        ownership::can_edit(&pool, skill, &foreign.id, "default")
            .await
            .unwrap()
    };
    assert!(!foreign_can_edit(&indexed).await);

    let revised = "# Replacement procedure\nUse the revised instructions for $subject.\n";
    let update = json!({"description": "Human rewritten guidance", "body": revised});
    api.put("/api/v1/skills/scout-guidance", update).await.ok();
    let saved = api.get("/api/v1/skills/scout-guidance").await.ok();
    assert_eq!(saved["body"], revised);
    assert_eq!(saved["description"], "Human rewritten guidance");
    let attributed = db::get_skill(&pool, name).await.unwrap().unwrap();
    let owner = attributed.created_by_agent_id.as_deref();
    assert_eq!(owner, Some(scout.id.as_str()));
    assert!(!foreign_can_edit(&attributed).await);

    let request = json!({
        "name": name, "mode": "isolated", "inputs": {"subject": "synthetic task"}
    });
    let execution = use_skill(&api, &host.id, request)
        .await
        .is(StatusCode::CREATED);
    let fork_id = execution["fork_id"].as_str().unwrap();
    let entries = db::get_history_entries(&pool, fork_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let seeded = serde_json::to_string(&entries).unwrap();
    assert!(seeded.contains("Use the revised instructions for synthetic task."));
    assert!(!seeded.contains(original));
}
