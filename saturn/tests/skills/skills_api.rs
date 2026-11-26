//! Skill REST surface: Anthropic Skills format compat + per-endpoint
//! happy paths and rejections (traversal, extension allowlist, name regex).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use saturn::config::Config;
use saturn::db;
use saturn::skills;
use tempfile::TempDir;
use tokio::time::{sleep, Duration};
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

#[tokio::test]
async fn parses_anthropic_style_skill_md() {
    // Parser-level check of format compat, independent of the API stack.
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
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &req,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .clone()
        .oneshot(crate::common::get_req("/api/v1/skills", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "release-notes");
}

/// The raw sqlx error names tables and SQL; it belongs in the log only.
#[tokio::test]
async fn skills_db_failure_returns_a_generic_message() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    sqlx::query("DROP TABLE agent_skills")
        .execute(&pool)
        .await
        .unwrap();

    let resp = app
        .oneshot(crate::common::get_req("/api/v1/skills", &cookie))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "db_error");
    assert_eq!(body["error"], "Internal database error");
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
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &req,
        ))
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

    let supporting_b64 = base64::engine::general_purpose::STANDARD.encode(b"example content");
    let req = serde_json::json!({
        "name": "release-notes",
        "description": "d",
        "body": "BODY-MARKER",
        "files": [{ "path": "examples/sample.md", "content_base64": supporting_b64 }],
    });
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &req,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = app
        .oneshot(crate::common::get_req(
            "/api/v1/skills/release-notes",
            &cookie,
        ))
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
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &create,
        ))
        .await
        .unwrap();

    let update = serde_json::json!({
        "description": "v2",
        "body": "BODY2",
    });
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            "/api/v1/skills/release-notes",
            &cookie,
            &update,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .oneshot(crate::common::get_req(
            "/api/v1/skills/release-notes",
            &cookie,
        ))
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
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &create,
        ))
        .await
        .unwrap();

    let resp = app
        .oneshot(crate::common::req(
            Method::DELETE,
            "/api/v1/skills/foo",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    assert!(db::get_skill(&pool, "foo").await.unwrap().is_none());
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
async fn delete_drops_ghost_row_when_files_are_gone() {
    let tmp = TempDir::new().unwrap();
    let cfg = config_with_skills_dir(tmp.path());
    let dir = cfg.skills.dir.clone();
    let (app, pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({"name": "foo", "description": "d", "body": "b"});
    app.clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &create,
        ))
        .await
        .unwrap();
    std::fs::remove_dir_all(std::path::Path::new(&dir).join("foo")).unwrap();

    let resp = app
        .oneshot(crate::common::req(
            Method::DELETE,
            "/api/v1/skills/foo",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NO_CONTENT,
        "a ghost row (files lost out-of-band) must still be deletable"
    );
    assert!(db::get_skill(&pool, "foo").await.unwrap().is_none());
}

#[tokio::test]
async fn supporting_file_path_traversal_blocked_by_api() {
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let create = serde_json::json!({"name": "foo", "description": "d", "body": "b"});
    app.clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &create,
        ))
        .await
        .unwrap();

    let resp = app
        .oneshot(crate::common::get_req(
            "/api/v1/skills/foo/files/..%2F..%2Fetc%2Fpasswd",
            &cookie,
        ))
        .await
        .unwrap();
    // 400 (validator) or 404 (canonicalize can't escape root) — key is no 200.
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
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &create,
        ))
        .await
        .unwrap();

    let resp = app
        .oneshot(crate::common::req(
            Method::DELETE,
            "/api/v1/skills/foo/files/SKILL.md",
            &cookie,
        ))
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
        .oneshot(crate::common::get_req("/api/v1/skills", &cookie))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn directory_equals_frontmatter_name_enforced() {
    // Happy path only; negative direction covered by validator unit tests.
    let tmp = TempDir::new().unwrap();
    let (app, _pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let req = serde_json::json!({"name": "abc", "description": "d", "body": "b"});
    let resp = app
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie,
            &req,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn import_tarball_round_trips_through_export() {
    // Export from one canvas, import into a fresh one — locks archive interop.
    let tmp1 = TempDir::new().unwrap();
    let (app1, _pool1) = test_app_with_config(config_with_skills_dir(tmp1.path())).await;
    let cookie1 = make_test_cookie(&app1, "u").await.unwrap();

    let create =
        serde_json::json!({"name": "exported", "description": "round-trip", "body": "hello"});
    app1.clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            &cookie1,
            &create,
        ))
        .await
        .unwrap();

    let resp = app1
        .oneshot(crate::common::get_req(
            "/api/v1/skills/exported/export",
            &cookie1,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!bytes.is_empty());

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
        .oneshot(crate::common::get_req("/api/v1/skills/exported", &cookie2))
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

/// Pack a skill dir (valid SKILL.md + given supporting files) into a .tar.gz.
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
    // Tar import must run the same extension allowlist the JSON path does.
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
    let got = app
        .clone()
        .oneshot(crate::common::get_req("/api/v1/skills/eviltar", &cookie))
        .await
        .unwrap();
    assert_eq!(
        got.status(),
        StatusCode::NOT_FOUND,
        "a rejected import must not leave an indexed skill"
    );
}

#[tokio::test]
async fn import_serializes_with_rest_create_without_ghosts_or_partial_files() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let archive = tarball_with_files("lock-race", &[("examples/import.md", b"import")]);

    let lock = skills::storage::skill_lock(tmp.path(), "lock-race");
    let guard = lock.lock().await;
    let import_app = app.clone();
    let import_cookie = cookie.clone();
    let import = tokio::spawn(async move {
        import_archive(&import_app, &import_cookie, archive)
            .await
            .status()
    });
    sleep(Duration::from_millis(25)).await;
    assert!(
        !import.is_finished(),
        "import must wait for the shared per-skill mutation lock"
    );

    let create_app = app.clone();
    let create_cookie = cookie.clone();
    let create = tokio::spawn(async move {
        create_app
            .oneshot(crate::common::json_req(
                Method::POST,
                "/api/v1/skills",
                &create_cookie,
                &serde_json::json!({
                    "name": "lock-race",
                    "description": "REST competitor",
                    "body": "REST competitor body"
                }),
            ))
            .await
            .unwrap()
            .status()
    });

    drop(guard);
    assert_eq!(import.await.unwrap(), StatusCode::CREATED);
    assert_eq!(create.await.unwrap(), StatusCode::CONFLICT);
    assert_eq!(db::list_skills(&pool).await.unwrap().len(), 1);

    let detail = app
        .oneshot(crate::common::get_req("/api/v1/skills/lock-race", &cookie))
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail = body_json(detail).await;
    assert_eq!(detail["body"], "body");
    assert!(detail["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| { file["path"] == "examples/import.md" && file["size_bytes"] == 6 }));
    assert!(std::fs::read_dir(tmp.path()).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        !name.starts_with(".lock-race.creating-")
    }));
}

#[tokio::test]
async fn oversized_multipart_import_leaves_no_archived_or_ghost_skill() {
    let tmp = TempDir::new().unwrap();
    let mut config = config_with_skills_dir(tmp.path());
    config.skills.max_skill_size_bytes = 1;
    let (app, pool) = test_app_with_config(config).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();
    let boundary = "----testboundaryTOO_BIG";
    let skill = b"---\nname: too-big\ndescription: d\n---\nbody";
    let mut multipart = Vec::new();
    multipart.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    multipart.extend_from_slice(
        b"Content-Disposition: form-data; name=\"SKILL.md\"; filename=\"SKILL.md\"\r\n\r\n",
    );
    multipart.extend_from_slice(skill);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let response = app
        .oneshot(
            Request::builder()
                .header("Cookie", &cookie)
                .method(Method::POST)
                .uri("/api/v1/skills/import")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(db::get_skill(&pool, "too-big").await.unwrap().is_none());
    assert!(!tmp.path().join("too-big").exists());
    assert!(tmp
        .path()
        .join("_archived")
        .read_dir()
        .unwrap()
        .next()
        .is_none());
}

#[tokio::test]
async fn import_tarball_with_invalid_name_is_rejected() {
    // Tar import must enforce the kebab-case name rule on the top-level dir.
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

// use_skill sets asker=User; response returns via the user-callback path.

async fn create_skill_json(app: &axum::Router, cookie: &str, json: serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            "/api/v1/skills",
            cookie,
            &json,
        ))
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
    // Agent-refused disable_model_invocation skills stay runnable via user REST.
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
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "reviewer"}),
        ))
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
    // Default mode is contextual (inherit host history); isolated stays selectable.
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

    // Default (no `mode`) = contextual: fork inherits host's 2 turns + seed row.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "summary"}),
        ))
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

    // mode=isolated → bare fork (snapshot=None): only the seeded procedure row.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "summary", "mode": "isolated"}),
        ))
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
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "model-only"}),
        ))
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
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "thing", "mode": "inline"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "invalid_mode");
}

#[tokio::test]
async fn user_invocation_rejects_zero_match_inputs() {
    // Keys matching no body placeholder would all be dropped by the render —
    // the fork would run with no inputs. Partial match / $ARGUMENTS pass.
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"write-memory","description":"d","body":"Write $title with $content"
        }),
    )
    .await;
    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({
            "name":"blob","description":"d","body":"Read $ARGUMENTS"
        }),
    )
    .await;
    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({
                "name": "write-memory",
                "inputs": {"target_file": "f", "instruction": "i"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_json(resp).await;
    assert_eq!(body["code"], "unmatched_inputs");
    let msg = body["error"].as_str().unwrap();
    assert!(
        msg.contains("$title, $content"),
        "must list body placeholders"
    );
    assert!(msg.contains("target_file"), "must list supplied keys");

    // One matching key (plus extras) passes.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({
                "name": "write-memory",
                "inputs": {"title": "t", "extra": "x"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // $ARGUMENTS bodies accept arbitrary keys.
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "blob", "inputs": {"whatever": 1}}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Omitted inputs on an args-taking skill → 400 missing_inputs (REST
    // mirrors the agent tool; a fork must never run with literal `$slots`).
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "write-memory"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "missing_inputs");

    // A blank string carries no payload — it must not slip past the gate
    // and render an empty $ARGUMENTS (or blank slots).
    let resp = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "write-memory", "inputs": ""}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "missing_inputs");

    // A bare value only fills $ARGUMENTS, which this body lacks → 400.
    let resp = app
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "write-memory", "inputs": "payload"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["code"], "unmatched_inputs");
}

#[tokio::test]
async fn user_invocation_input_gate_follows_disk_not_db_row() {
    // Desynced index: DB row claims a hint, SKILL.md on disk is argless.
    // The gate must follow the file (same source as the rendered body).
    let tmp = TempDir::new().unwrap();
    let cfg = config_with_skills_dir(tmp.path());
    let skills_dir = cfg.skills.dir.clone();
    let (app, pool) = test_app_with_config(cfg).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    let fm_disk = skills::models::Frontmatter {
        name: Some("desync".into()),
        description: Some("d".into()),
        ..Default::default()
    };
    skills::storage::write_skill(
        std::path::Path::new(&skills_dir),
        "desync",
        &fm_disk,
        "Just tidy up.",
        &skills::models::SaturnSidecar::default(),
        false,
    )
    .unwrap();
    let mut fm_db = fm_disk.clone();
    fm_db.argument_hint = Some("[stale-hint]".into());
    let row = skills::index::skill_row_from_parts(
        "desync",
        &fm_db,
        &skills::models::SaturnSidecar::default(),
        "desync",
        1,
    );
    db::upsert_skill(&pool, &row).await.unwrap();

    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();
    let resp = app
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "desync"}),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CREATED,
        "stale DB hint must not force inputs the file-derived render ignores"
    );
}

#[tokio::test]
async fn user_invocation_argless_skill_ignores_inputs() {
    // An argless skill stays invocable with or without (ignored) inputs.
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "u").await.unwrap();

    create_skill_json(
        &app,
        &cookie,
        serde_json::json!({"name":"tidy","description":"d","body":"Just tidy up."}),
    )
    .await;
    let host = db::create_agent(&pool, "host", None, None, None, None, None, None, false)
        .await
        .unwrap();

    let resp = app
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "tidy", "inputs": {"stray": 1}}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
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
        .oneshot(crate::common::json_req(
            Method::POST,
            &format!("/api/v1/agents/{}/use_skill", host.id),
            &cookie,
            &serde_json::json!({"name": "nope"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn skill_read_metadata_preserves_actual_provenance_usage_and_terminated_associations() {
    let tmp = TempDir::new().unwrap();
    let (app, pool) = test_app_with_config(config_with_skills_dir(tmp.path())).await;
    let cookie = make_test_cookie(&app, "metadata").await.unwrap();
    create_skill_json(&app, &cookie, serde_json::json!({"name":"metadata-proof", "description":"proof", "body":"Shared instructions", "when_to_use":"During proof", "argument_hint":"source"})).await;
    let agent = crate::common::create_test_agent(&pool, "metadata agent", None).await;
    db::attach_skill(
        &pool,
        &agent.id,
        "metadata-proof",
        db::AttachedBy::User,
        100,
    )
    .await
    .unwrap();
    db::bump_skill_usage(&pool, &agent.id, "metadata-proof", 200)
        .await
        .unwrap();
    db::force_terminate_agent(&pool, &agent.id).await.unwrap();
    for path in ["/api/v1/skills", "/api/v1/skills/metadata-proof"] {
        let response = app
            .clone()
            .oneshot(crate::common::get_req(path, &cookie))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let item = if body.is_array() { &body[0] } else { &body };
        assert_eq!(item["when_to_use"], "During proof");
        assert_eq!(item["associations"][0]["agent_id"], agent.id);
        assert_eq!(item["associations"][0]["attached_by"], "user");
        assert_eq!(item["associations"][0]["use_count"], 1);
        assert_eq!(item["associations"][0]["last_used_at"], 200);
    }
    sqlx::query("DROP TABLE agent_skills")
        .execute(&pool)
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(crate::common::get_req("/api/v1/skills", &cookie))
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed association reads must not claim empty membership"
    );
}

#[tokio::test]
async fn human_rewrites_scout_skill_and_subsequent_invocation_uses_saved_body() {
    let tmp = TempDir::new().unwrap();
    let mut config = config_with_skills_dir(tmp.path());
    config.workspace.enabled = false;
    let (app, pool) = test_app_with_config(config).await;
    let cookie = make_test_cookie(&app, "operator").await.unwrap();
    let host = crate::common::create_test_agent(&pool, "Host", None).await;
    let foreign = crate::common::create_test_agent(&pool, "Other writer", None).await;
    let scout = db::create_ephemeral_agent(
        &pool, "Scout", None, None, None, None, None, None, &host.id, None,
    )
    .await
    .unwrap();
    db::mark_skill_scout(&pool, &scout.id).await.unwrap();
    let fm = skills::models::Frontmatter {
        name: Some("scout-guidance".into()),
        description: Some("Generated guidance".into()),
        ..Default::default()
    };
    let sidecar = skills::models::SaturnSidecar {
        created_by_agent_id: Some(scout.id.clone()),
        created_at: 1,
        updated_at: 1,
        ..Default::default()
    };
    skills::storage::write_skill(
        tmp.path(),
        "scout-guidance",
        &fm,
        "Original Scout procedure",
        &sidecar,
        false,
    )
    .unwrap();
    let row =
        skills::index::skill_row_from_parts("scout-guidance", &fm, &sidecar, "scout-guidance", 1);
    db::upsert_skill(&pool, &row).await.unwrap();
    assert!(
        !skills::ownership::can_edit(&pool, &row, &foreign.id, "default")
            .await
            .unwrap()
    );

    let revised = "# Replacement procedure\nUse the revised instructions for $subject.\n";
    let update = serde_json::json!({"description":"Human rewritten guidance", "body":revised});
    let response = app
        .clone()
        .oneshot(crate::common::json_req(
            Method::PUT,
            "/api/v1/skills/scout-guidance",
            &cookie,
            &update,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = app
        .clone()
        .oneshot(crate::common::get_req(
            "/api/v1/skills/scout-guidance",
            &cookie,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = body_json(response).await;
    assert_eq!(saved["body"], revised);
    assert_eq!(saved["description"], "Human rewritten guidance");
    let attributed = db::get_skill(&pool, "scout-guidance")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        attributed.created_by_agent_id.as_deref(),
        Some(scout.id.as_str())
    );
    assert!(
        !skills::ownership::can_edit(&pool, &attributed, &foreign.id, "default")
            .await
            .unwrap()
    );

    let response = app.oneshot(crate::common::json_req(
        Method::POST, &format!("/api/v1/agents/{}/use_skill", host.id), &cookie,
        &serde_json::json!({"name":"scout-guidance", "mode":"isolated", "inputs":{"subject":"synthetic task"}}),
    )).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let execution = body_json(response).await;
    let fork_id = execution["fork_id"].as_str().unwrap();
    let entries = db::get_history_entries(&pool, fork_id, 100, 0, db::HistoryOrder::Asc)
        .await
        .unwrap();
    let seeded = serde_json::to_string(&entries).unwrap();
    assert!(seeded.contains("Use the revised instructions for synthetic task."));
    assert!(!seeded.contains("Original Scout procedure"));
}
