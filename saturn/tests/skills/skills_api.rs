//! Skill REST surface — Phase 1 integration tests.
//!
//! Locks the on-disk
//! format compatibility with Anthropic's Claude Skills + every endpoint's
//! happy-path + key rejection cases (path traversal, file-extension allowlist,
//! size cap, name regex, frontmatter validity).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use saturn::config::Config;
use saturn::db;
use saturn::skills;
use tempfile::TempDir;
use tower::ServiceExt;

use crate::common::{body_json, make_test_cookie, test_app_with_config};

fn config_with_skills_dir(dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.session.secret =
        Some("test_secret_test_secret_test_secret_test_secret_test_secret_0000".into());
    cfg.credentials.key =
        Some("test_cred_key_test_cred_key_test_cred_key_test_cred_key_00000000".into());
    cfg.skills.enabled = true;
    cfg.skills.dir = dir.display().to_string();
    cfg
}

/// A fixture modeled byte-for-byte after Anthropic's Claude Skills format
/// (verified against `anthropics/skills/skills/*/SKILL.md`). Locks that
/// Saturn parses real-world packages without modification.
const ANTHROPIC_STYLE_SKILL_MD: &str = "---\n\
name: release-notes\n\
description: Generate user-facing release notes from a git diff.\n\
when_to_use: When the user asks for release notes or to summarize changes for a release.\n\
allowed-tools:\n  - Bash\n  - Read\n\
argument-hint: \"[diff-source]\"\n\
---\n\n\
# Release notes\n\n\
Read `$ARGUMENTS` and group changes into Features / Fixes / Breaking.\n";

#[tokio::test]
async fn parses_anthropic_style_skill_md() {
    // Lower-level than the REST surface — verifies the format compatibility
    // claim independently of the API stack.
    let parsed = skills::parse_skill_md(ANTHROPIC_STYLE_SKILL_MD).unwrap();
    assert_eq!(parsed.frontmatter.name.as_deref(), Some("release-notes"));
    assert!(parsed
        .frontmatter
        .description
        .as_deref()
        .unwrap()
        .contains("release notes"));
    let tools = skills::parser::coerce_string_list(&parsed.frontmatter.allowed_tools);
    assert_eq!(tools, vec!["Bash", "Read"]);
    assert_eq!(
        parsed.frontmatter.argument_hint.as_deref(),
        Some("[diff-source]")
    );
    skills::validate_frontmatter(&parsed.frontmatter, Some("release-notes")).unwrap();
}

#[tokio::test]
async fn post_skills_creates_and_lists() {
    let tmp = TempDir::new().unwrap();
    let cfg = config_with_skills_dir(tmp.path());
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let req = serde_json::json!({
        "name": "release-notes",
        "description": "Generate release notes.",
        "body": "# Steps\n1. Read diff\n2. Group changes\n",
        "allowed_tools": ["Bash", "Read"],
        "when_to_use": "When the user asks for release notes.",
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "release-notes");
}

#[tokio::test]
async fn post_skills_rejects_invalid_name() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let req = serde_json::json!({
        "name": "Bad_Name",
        "description": "x",
        "body": "y",
    });
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "invalid_name");
}

#[tokio::test]
async fn get_skill_returns_body_files_and_frontmatter() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    // Create with a supporting file (base64-encoded).
    let supporting_b64 = base64::engine::general_purpose::STANDARD.encode(b"example content");
    let req = serde_json::json!({
        "name": "release-notes",
        "description": "d",
        "body": "BODY-MARKER",
        "files": [{ "path": "examples/sample.md", "content_base64": supporting_b64 }],
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills/release-notes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["name"], "release-notes");
    assert!(body["body"].as_str().unwrap().contains("BODY-MARKER"));
    assert_eq!(body["frontmatter"]["name"], "release-notes");
    let files = body["files"].as_array().unwrap();
    assert!(files.iter().any(|f| f["path"] == "examples/sample.md"));
}

#[tokio::test]
async fn put_skills_updates_body_and_frontmatter() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({
        "name": "release-notes",
        "description": "v1",
        "body": "BODY1",
    });
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(create.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let update = serde_json::json!({
        "description": "v2",
        "body": "BODY2",
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::PUT)
                .uri("/api/v1/skills/release-notes")
                .header("content-type", "application/json")
                .body(Body::from(update.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills/release-notes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_json(resp).await;
    assert_eq!(body["description"], "v2");
    assert!(body["body"].as_str().unwrap().contains("BODY2"));
}

#[tokio::test]
async fn delete_moves_to_archived_and_drops_index() {
    let tmp = TempDir::new().unwrap();
    let cfg = config_with_skills_dir(tmp.path());
    let dir = cfg.skills.dir.clone();
    let (app, pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({"name": "foo", "description": "d", "body": "b"});
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(create.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri("/api/v1/skills/foo")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // DB row dropped.
    assert!(db::get_skill(&pool, "foo").await.unwrap().is_none());
    // Filesystem dir moved to _archived/.
    let root = std::path::Path::new(&dir);
    assert!(!root.join("foo").exists());
    let archived_entries: Vec<_> = std::fs::read_dir(root.join("_archived"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(archived_entries
        .iter()
        .any(|e| e.file_name().to_string_lossy().starts_with("foo-")));
}

#[tokio::test]
async fn supporting_file_path_traversal_blocked_by_api() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({"name": "foo", "description": "d", "body": "b"});
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(create.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills/foo/files/..%2F..%2Fetc%2Fpasswd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // Either 400 invalid_file_path (validator) or 404 not_found (canonicalize
    // doesn't escape root). Both reject; the *important* thing is no 200.
    assert!(
        resp.status() == StatusCode::BAD_REQUEST || resp.status() == StatusCode::NOT_FOUND,
        "expected 400 or 404, got {}",
        resp.status()
    );
}

#[tokio::test]
async fn delete_supporting_file_refuses_skill_md_via_api() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({"name": "foo", "description": "d", "body": "b"});
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(create.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::DELETE)
                .uri("/api/v1/skills/foo/files/SKILL.md")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::INTERNAL_SERVER_ERROR
            || resp.status() == StatusCode::BAD_REQUEST,
        "got {}",
        resp.status()
    );
}

#[tokio::test]
async fn enabled_false_returns_503() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config_with_skills_dir(tmp.path());
    cfg.skills.enabled = false;
    let (app, _pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn directory_equals_frontmatter_name_enforced() {
    // Caller sends `name=foo` in JSON; the frontmatter Saturn writes derives
    // from that same name. The validator's directory==name check should pass
    // here. Negative-direction check is covered at the parser/validator unit
    // level (`validate::tests::frontmatter_enforces_directory_equality`).
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let req = serde_json::json!({"name": "abc", "description": "d", "body": "b"});
    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn import_tarball_round_trips_through_export() {
    // Create skill A in canvas-1, export it, then import the same archive
    // into a fresh canvas-2 and verify it lands intact. Locks the
    // drag-and-drop interop story.
    let tmp1 = TempDir::new().unwrap();
    let (app1, _pool1) = test_app_with_config(config_with_skills_dir(tmp1.path())).await;
    let cookie1 = make_test_cookie(&app1, "u").await.unwrap();

    let create =
        serde_json::json!({"name": "exported", "description": "round-trip", "body": "hello"});
    app1.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie1)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(create.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    let resp = app1
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie1)
                .uri("/api/v1/skills/exported/export")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!bytes.is_empty());

    // Spin up a fresh canvas + multipart-POST the archive.
    let tmp2 = TempDir::new().unwrap();
    let (app2, _pool2) = test_app_with_config(config_with_skills_dir(tmp2.path())).await;
    let cookie2 = make_test_cookie(&app2, "u").await.unwrap();

    let boundary = "----testboundary12345";
    let mut multipart = Vec::new();
    multipart.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
    multipart.extend_from_slice(
        b"Content-Disposition: form-data; name=\"archive\"; filename=\"exported.tar.gz\"\r\n",
    );
    multipart.extend_from_slice(b"Content-Type: application/gzip\r\n\r\n");
    multipart.extend_from_slice(&bytes);
    multipart.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

    let resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie2)
                .method(Method::POST)
                .uri("/api/v1/skills/import")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .body(Body::from(multipart))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "import must succeed");

    let resp = app2
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie2)
                .uri("/api/v1/skills/exported")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["name"], "exported");
    assert!(body["body"].as_str().unwrap().contains("hello"));
}

/// POST a raw `.tar.gz` to `/skills/import` via the multipart `archive` field.
async fn import_archive(
    app: &axum::Router,
    cookie: &str,
    bytes: Vec<u8>,
) -> axum::response::Response {
    let boundary = "----testboundaryIMPORT";
    let mut mp = Vec::new();
    mp.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
    mp.extend_from_slice(
        b"Content-Disposition: form-data; name=\"archive\"; filename=\"x.tar.gz\"\r\n",
    );
    mp.extend_from_slice(b"Content-Type: application/gzip\r\n\r\n");
    mp.extend_from_slice(&bytes);
    mp.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
    app.clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .method(Method::POST)
                .uri("/api/v1/skills/import")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={}", boundary),
                )
                .body(Body::from(mp))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Build a `.tar.gz` of a skill dir containing exactly the given supporting
/// files (plus a valid SKILL.md), using the crate's own packer.
fn tarball_with_files(name: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let src = TempDir::new().unwrap();
    let fm = skills::models::Frontmatter {
        name: Some(name.to_string()),
        description: Some("ok".into()),
        ..Default::default()
    };
    skills::storage::write_skill(
        src.path(),
        name,
        &fm,
        "body",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();
    for (rel, content) in files {
        let dst = src.path().join(name).join(rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(dst, content).unwrap();
    }
    skills::storage::pack_tar_gz(src.path(), name).unwrap()
}

#[tokio::test]
async fn import_tarball_with_disallowed_file_is_rejected() {
    // A structurally-valid skill that ALSO carries a disallowed file type. The
    // tar import path must run the same extension allowlist the POST/multipart
    // paths do — historically it bypassed all validation.
    let bytes = tarball_with_files("eviltar", &[("pwn.sh", b"#!/bin/sh\n:(){ :|:& };:\n")]);
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let resp = import_archive(&app, &cookie, bytes).await;
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "tarball with a disallowed file type must be rejected"
    );
    // Rolled back — not indexed.
    let got = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .uri("/api/v1/skills/eviltar")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        got.status(),
        StatusCode::NOT_FOUND,
        "a rejected import must not leave an indexed skill"
    );
}

#[tokio::test]
async fn import_tarball_with_invalid_name_is_rejected() {
    // Top-level dir name fails the kebab-case rule → the tar path must reject
    // it (name validation was bypassed before).
    let bytes = tarball_with_files("Bad_Name", &[]);
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let resp = import_archive(&app, &cookie, bytes).await;
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "tarball with an invalid skill name must be rejected"
    );
}

// =============================================================================
// User invocation — POST /agents/{id}/use_skill (Phase 2 stretch).
// The legitimate channel for `disable-model-invocation` skills: a human runs
// them via a host agent. asker=User; result returns via the user-callback path.
// =============================================================================

async fn create_skill_json(app: &axum::Router, cookie: &str, json: serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", cookie)
                .method(Method::POST)
                .uri("/api/v1/skills")
                .header("content-type", "application/json")
                .body(Body::from(json.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "skill create must succeed"
    );
}

#[tokio::test]
async fn user_can_invoke_disable_model_invocation_skill() {
    // The headline fix: a skill the AGENT tool refuses (disable-model-invocation)
    // is still runnable by a USER via the REST endpoint.
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"reviewer",
            "description":"Review the diff.",
            "body":"Review it.",
            "disable_model_invocation": true
        }),
    )
    .await;

    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"reviewer"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "user invocation must succeed even though disable_model_invocation=true"
    );
    let body = body_json(resp).await;
    assert!(body["fork_id"].is_string());
    assert!(body["callback_id"].is_string());

    // A skill fork was spawned under the host.
    let agents = db::list_agents(&pool, None, true).await.unwrap();
    assert!(
        agents
            .iter()
            .any(|a| a.ephemeral_parent_id.as_deref() == Some(host.id.as_str())),
        "a fork should exist parented to the host"
    );
}

#[tokio::test]
async fn user_invocation_defaults_to_contextual_isolated_still_selectable() {
    // The user-invoke endpoint defaults to contextual (inherit the host's
    // history) but still accepts isolated (a bare fork with no inherited rows).
    use genai::chat::{ChatMessage, ChatRole, MessageContent};

    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"summary","description":"d","body":"Summarize the conversation above."
        }),
    )
    .await;

    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();
    // Give the host two settled turns of history.
    for t in ["turn-1", "turn-2"] {
        let msg = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_text(t),
            options: None,
        };
        db::append_history_message(&pool, &host.id, &msg, None, Some("self"))
            .await
            .unwrap();
    }

    // Default mode (no `mode` field) → contextual: the fork inherits the host's
    // two turns plus its seeded procedure row.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"summary"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let fork_id = body_json(resp).await["fork_id"]
        .as_str()
        .unwrap()
        .to_string();
    let fork_hist = db::get_history_messages(&pool, &fork_id).await.unwrap();
    assert_eq!(
        fork_hist.len(),
        3,
        "default (contextual) fork must inherit the host's 2 turns plus its seed row"
    );

    // mode=isolated is still selectable and produces a bare fork (snapshot=None
    // → only the seeded procedure row, no inherited history).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"summary","mode":"isolated"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "isolated must remain a selectable mode"
    );
    let iso_fork_id = body_json(resp).await["fork_id"]
        .as_str()
        .unwrap()
        .to_string();
    let iso_hist = db::get_history_messages(&pool, &iso_fork_id).await.unwrap();
    assert_eq!(
        iso_hist.len(),
        1,
        "isolated fork must see ONLY its seeded procedure row"
    );
}

#[tokio::test]
async fn user_invocation_rejects_user_invocable_false() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"model-only",
            "description":"agents only",
            "body":"x",
            "user_invocable": false
        }),
    )
    .await;

    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"model-only"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(resp).await["code"], "user_invocation_disabled");
}

#[tokio::test]
async fn user_invocation_rejects_inline_mode() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"thing","description":"d","body":"b"
        }),
    )
    .await;
    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"thing","mode":"inline"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "invalid_mode");
}

#[tokio::test]
async fn user_invocation_unknown_skill_404() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri(format!("/api/v1/agents/{}/use_skill", host.id))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"nope"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
