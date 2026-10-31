#[path = "common/mod.rs"]
mod common;

use saturn::skills::{self, models::Frontmatter, models::SaturnSidecar, storage};
use tempfile::TempDir;

fn seed_skill(root: &std::path::Path) {
    storage::ensure_root(root).unwrap();
    storage::write_skill(
        root,
        "fixture",
        &Frontmatter {
            name: Some("fixture".into()),
            description: Some("Original description".into()),
            ..Default::default()
        },
        "Original body",
        &SaturnSidecar::default(),
        false,
    )
    .unwrap();
}

#[test]
fn supporting_mutations_reject_normalized_structural_paths_but_allow_nested_files() {
    let tmp = TempDir::new().unwrap();
    seed_skill(tmp.path());
    let md = std::fs::read(storage::skill_md_path(tmp.path(), "fixture")).unwrap();
    let sidecar = std::fs::read(storage::sidecar_path(tmp.path(), "fixture")).unwrap();
    let allowed = vec!["md".into(), "yaml".into()];
    for path in [
        "SKILL.md",
        "./SKILL.md",
        ".//./SKILL.md/",
        "_saturn.yaml",
        "./_saturn.yaml",
    ] {
        assert!(
            skills::validate::validate_supporting_file_path(path).is_err(),
            "{path}"
        );
        let files = [serde_json::json!({"path": path, "content": "replacement"})];
        assert!(
            skills::load::parse_supporting_files(&files, &allowed).is_err(),
            "{path}"
        );
        assert!(
            storage::write_supporting_file(tmp.path(), "fixture", path, b"replacement").is_err(),
            "{path}"
        );
        assert!(
            storage::delete_supporting_file(tmp.path(), "fixture", path).is_err(),
            "{path}"
        );
        assert!(
            storage::write_new_skill_atomically(
                tmp.path(),
                "new",
                "skill",
                "sidecar",
                &[(path, "replacement")]
            )
            .is_err(),
            "{path}"
        );
        assert!(!tmp.path().join("new").exists());
    }
    assert_eq!(
        std::fs::read(storage::skill_md_path(tmp.path(), "fixture")).unwrap(),
        md
    );
    assert_eq!(
        std::fs::read(storage::sidecar_path(tmp.path(), "fixture")).unwrap(),
        sidecar
    );
    for path in ["nested/SKILL.md", "nested/_saturn.yaml", "notes.md"] {
        skills::validate::validate_supporting_file_path(path).unwrap();
        storage::write_supporting_file(tmp.path(), "fixture", path, b"nested").unwrap();
        storage::delete_supporting_file(tmp.path(), "fixture", path).unwrap();
    }
    let archive = storage::pack_tar_gz(tmp.path(), "fixture").unwrap();
    let imported = TempDir::new().unwrap();
    storage::ensure_root(imported.path()).unwrap();
    storage::unpack_tar_gz(imported.path(), &archive, 1024 * 1024).unwrap();
    assert_eq!(
        std::fs::read(storage::skill_md_path(imported.path(), "fixture")).unwrap(),
        md
    );
    assert_eq!(
        std::fs::read(storage::sidecar_path(imported.path(), "fixture")).unwrap(),
        sidecar
    );
}

#[cfg(unix)]
#[test]
fn supporting_mutations_reject_symlink_aliases_to_structural_files() {
    let tmp = TempDir::new().unwrap();
    seed_skill(tmp.path());
    for name in ["SKILL.md", "_saturn.yaml"] {
        let original = tmp.path().join("fixture").join(name);
        let contents = std::fs::read(&original).unwrap();
        let alias = format!("alias-{name}");
        std::os::unix::fs::symlink(&original, tmp.path().join("fixture").join(&alias)).unwrap();
        assert!(
            storage::write_supporting_file(tmp.path(), "fixture", &alias, b"replacement").is_err()
        );
        assert!(storage::delete_supporting_file(tmp.path(), "fixture", &alias).is_err());
        assert_eq!(std::fs::read(&original).unwrap(), contents);
    }
}

async fn attachment_fixture() -> (saturn::db::SqlitePool, String) {
    let pool = common::test_pool().await;
    let agent = common::create_test_agent(&pool, "fixture", None).await;
    let skill = skills::index::skill_row_from_parts(
        "fixture",
        &Frontmatter {
            name: Some("fixture".into()),
            description: Some("Original description".into()),
            ..Default::default()
        },
        &SaturnSidecar::default(),
        "fixture",
        1,
    );
    saturn::db::insert_skill(&pool, &skill).await.unwrap();
    (pool, agent.id)
}

#[tokio::test]
async fn user_promotion_before_agent_delete_preserves_pin_and_usage() {
    use saturn::db::{self, AttachedBy};
    let (pool, agent) = attachment_fixture().await;
    db::attach_skill(&pool, &agent, "fixture", AttachedBy::SelfAttached, 10)
        .await
        .unwrap();
    db::bump_skill_usage(&pool, &agent, "fixture", 20)
        .await
        .unwrap();
    let stale = db::get_skill_attachment(&pool, &agent, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stale.attached_by, "self");
    assert!(
        db::attach_skill(&pool, &agent, "fixture", AttachedBy::User, 30)
            .await
            .unwrap()
    );
    assert!(!db::detach_skill_unless_user(&pool, &agent, "fixture")
        .await
        .unwrap());
    let pinned = db::get_skill_attachment(&pool, &agent, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.attached_by, "user");
    assert_eq!(pinned.attached_at, 30);
    assert_eq!(pinned.use_count, 1);
    assert_eq!(pinned.last_used_at, Some(20));
    for by in [
        AttachedBy::User,
        AttachedBy::Scout,
        AttachedBy::SelfAttached,
    ] {
        assert!(!db::attach_skill(&pool, &agent, "fixture", by, 40)
            .await
            .unwrap());
    }
    let unchanged = db::get_skill_attachment(&pool, &agent, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.attached_at, 30);
    assert_eq!(unchanged.use_count, 1);
    assert_eq!(unchanged.last_used_at, Some(20));
    assert!(db::detach_skill(&pool, &agent, "fixture").await.unwrap());
}

#[tokio::test]
async fn agent_delete_before_user_attach_recreates_a_user_pin() {
    use saturn::db::{self, AttachedBy};
    let (pool, agent) = attachment_fixture().await;
    db::attach_skill(&pool, &agent, "fixture", AttachedBy::Scout, 10)
        .await
        .unwrap();
    assert!(db::detach_skill_unless_user(&pool, &agent, "fixture")
        .await
        .unwrap());
    assert!(
        db::attach_skill(&pool, &agent, "fixture", AttachedBy::User, 30)
            .await
            .unwrap()
    );
    let pinned = db::get_skill_attachment(&pool, &agent, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.attached_by, "user");
    assert_eq!(pinned.attached_at, 30);
    assert_eq!(pinned.use_count, 0);
    assert_eq!(pinned.last_used_at, None);
    assert!(!db::detach_skill_unless_user(&pool, &agent, "fixture")
        .await
        .unwrap());
}

#[tokio::test]
async fn competing_user_promotion_and_agent_delete_always_leave_a_user_pin() {
    use saturn::db::{self, AttachedBy};
    let (pool, agent) = attachment_fixture().await;
    db::attach_skill(&pool, &agent, "fixture", AttachedBy::SelfAttached, 10)
        .await
        .unwrap();
    let (promoted, deleted) = tokio::join!(
        db::attach_skill(&pool, &agent, "fixture", AttachedBy::User, 30),
        db::detach_skill_unless_user(&pool, &agent, "fixture"),
    );
    assert!(promoted.unwrap());
    deleted.unwrap();
    let pinned = db::get_skill_attachment(&pool, &agent, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.attached_by, "user");
    assert_eq!(pinned.attached_at, 30);
}

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tower::ServiceExt;

type DiskContents = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn disk_contents(dir: &Path) -> DiskContents {
    fn visit(base: &Path, current: &Path, files: &mut DiskContents) {
        for entry in std::fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            let contents = if path.is_dir() {
                None
            } else {
                Some(std::fs::read(&path).unwrap())
            };
            files.insert(path.strip_prefix(base).unwrap().to_path_buf(), contents);
            if path.is_dir() {
                visit(base, &path, files);
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(dir, dir, &mut files);
    files
}

struct RestFixture {
    root: TempDir,
    app: axum::Router,
    pool: saturn::db::SqlitePool,
    cookie: String,
}

impl RestFixture {
    async fn new(cap: u64) -> Self {
        let root = TempDir::new().unwrap();
        let mut config = common::test_config();
        config.skills.enabled = true;
        config.skills.dir = root.path().display().to_string();
        config.skills.max_skill_size_bytes = cap;
        let (app, pool) = common::test_app_with_config(config).await;
        let cookie = common::make_test_cookie(&app, "u").await.unwrap();
        seed_skill(root.path());
        let parsed =
            skills::parse_skill_md(&storage::read_skill_md(root.path(), "fixture").unwrap())
                .unwrap();
        let row = skills::index::skill_row_from_parts(
            "fixture",
            &parsed.frontmatter,
            &SaturnSidecar::default(),
            "fixture",
            0,
        );
        saturn::db::insert_skill(&pool, &row).await.unwrap();
        Self {
            root,
            app,
            pool,
            cookie,
        }
    }

    async fn request(&self, method: Method, uri: &str, body: Value) -> Response {
        self.app
            .clone()
            .oneshot(common::json_req(method, uri, &self.cookie, &body))
            .await
            .unwrap()
    }

    async fn upload(&self, path: &str, content: &[u8]) -> Response {
        let mut body = format!("--boundary\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\n{path}\r\n--boundary\r\nContent-Disposition: form-data; name=\"content\"; filename=\"file.md\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n--boundary--\r\n");
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/skills/fixture/files")
                    .header("Cookie", &self.cookie)
                    .header("Host", "localhost")
                    .header("Origin", common::TEST_ORIGIN)
                    .header("Content-Type", "multipart/form-data; boundary=boundary")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn contents(&self) -> (DiskContents, Value) {
        let index = saturn::db::get_skill(&self.pool, "fixture")
            .await
            .unwrap()
            .unwrap();
        (
            disk_contents(self.root.path()),
            serde_json::to_value(index).unwrap(),
        )
    }
}

#[tokio::test]
async fn rejected_rest_edits_preserve_old_bytes_sidecar_and_index() {
    let fixture = RestFixture::new(512).await;
    storage::write_supporting_file(
        fixture.root.path(),
        "fixture",
        "reference.md",
        b"original reference",
    )
    .unwrap();
    let before = fixture.contents().await;
    let response = fixture
        .request(
            Method::PUT,
            "/api/v1/skills/fixture",
            json!({"description": "New description", "body": "x".repeat(1024)}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fixture.contents().await, before);
    let response = fixture.upload("reference.md", &vec![b'x'; 1024]).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fixture.contents().await, before);
    let response = fixture.upload("new/reference.md", &vec![b'x'; 1024]).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fixture.contents().await, before);
    let response = fixture
        .upload("reference.md", b"accepted replacement")
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        storage::read_supporting_file(fixture.root.path(), "fixture", "reference.md").unwrap(),
        b"accepted replacement"
    );
    let response = fixture
        .request(
            Method::PUT,
            "/api/v1/skills/fixture",
            json!({"description": "Accepted", "body": "Accepted body"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        saturn::db::get_skill(&fixture.pool, "fixture")
            .await
            .unwrap()
            .unwrap()
            .description,
        "Accepted"
    );
}

#[tokio::test]
async fn rest_update_restores_exact_disk_on_save_and_index_failures() {
    let fixture = RestFixture::new(1024 * 1024).await;
    let sidecar = storage::sidecar_path(fixture.root.path(), "fixture");
    std::fs::remove_file(&sidecar).unwrap();
    let before = fixture.contents().await;
    sqlx::query("CREATE TRIGGER reject_skill_update BEFORE UPDATE ON skills BEGIN SELECT RAISE(FAIL, 'injected index failure'); END").execute(&fixture.pool).await.unwrap();
    let response = fixture
        .request(
            Method::PUT,
            "/api/v1/skills/fixture",
            json!({"description": "Rejected", "body": "Rejected body"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
    sqlx::query("DROP TRIGGER reject_skill_update")
        .execute(&fixture.pool)
        .await
        .unwrap();
    std::fs::create_dir(&sidecar).unwrap();
    std::fs::write(
        sidecar.join("preserved.txt"),
        "directory occupying sidecar path",
    )
    .unwrap();
    let before = fixture.contents().await;
    let response = fixture
        .request(
            Method::PUT,
            "/api/v1/skills/fixture",
            json!({"description": "Rejected", "body": "Rejected body"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
    let blocked = fixture.root.path().join("fixture/blocked.md");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("preserved.md"), "original").unwrap();
    let before = fixture.contents().await;
    let response = fixture.upload("blocked.md", b"rejected").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
}

#[tokio::test]
async fn rest_supporting_routes_reject_structural_aliases_without_mutation() {
    let fixture = RestFixture::new(1024 * 1024).await;
    let before = fixture.contents().await;
    for path in ["SKILL.md", "./SKILL.md", ".//_saturn.yaml", "_saturn.yaml"] {
        let response = fixture.upload(path, b"rejected").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let response = fixture
            .request(
                Method::DELETE,
                &format!("/api/v1/skills/fixture/files/{path}"),
                Value::Null,
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(fixture.contents().await, before);
        let response = fixture
            .request(
                Method::POST,
                "/api/v1/skills",
                json!({
                    "name": "new", "description": "New skill", "body": "Body",
                    "files": [{"path": path, "content_base64": "cmVqZWN0ZWQ="}],
                }),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(fixture.contents().await, before);
        assert!(saturn::db::get_skill(&fixture.pool, "new")
            .await
            .unwrap()
            .is_none());
    }
    assert_eq!(
        fixture
            .upload("nested/SKILL.md", b"nested body")
            .await
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        fixture
            .request(
                Method::DELETE,
                "/api/v1/skills/fixture/files/nested/SKILL.md",
                Value::Null
            )
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn rest_create_failures_leave_no_payload_archive_or_index() {
    let fixture = RestFixture::new(512).await;
    let before = fixture.contents().await;
    for (files, body, expected) in [
        (
            json!([{"path": "reference.md", "content_base64": "not base64!"}]),
            "Body".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (json!([]), "x".repeat(1024), StatusCode::PAYLOAD_TOO_LARGE),
        (
            json!([{"path": "node.md", "content_base64": "eA=="}, {"path": "node.md/child.md", "content_base64": "eQ=="}]),
            "Body".to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let response = fixture
            .request(
                Method::POST,
                "/api/v1/skills",
                json!({"name": "new", "description": "New skill", "body": body, "files": files}),
            )
            .await;
        assert_eq!(response.status(), expected);
        assert_eq!(fixture.contents().await, before);
        assert!(saturn::db::get_skill(&fixture.pool, "new")
            .await
            .unwrap()
            .is_none());
    }
    sqlx::query("CREATE TRIGGER reject_skill_insert BEFORE INSERT ON skills BEGIN SELECT RAISE(FAIL, 'injected index failure'); END").execute(&fixture.pool).await.unwrap();
    let response = fixture
        .request(
            Method::POST,
            "/api/v1/skills",
            json!({"name": "new", "description": "New skill", "body": "Body"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
    assert!(saturn::db::get_skill(&fixture.pool, "new")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn rest_create_publishes_binary_files_and_last_normalized_duplicate() {
    let fixture = RestFixture::new(512).await;
    let binary = [0, 0xff, 0x80, 42];
    let response = fixture.request(Method::POST, "/api/v1/skills", json!({
        "name": "new", "description": "New skill", "body": "Body",
        "files": [
            {"path": "reference.md", "content_base64": base64::engine::general_purpose::STANDARD.encode(vec![b'x'; 1024])},
            {"path": "./reference.md", "content_base64": base64::engine::general_purpose::STANDARD.encode(binary)},
        ],
    })).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        storage::read_supporting_file(fixture.root.path(), "new", "reference.md").unwrap(),
        binary
    );
    assert!(saturn::db::get_skill(&fixture.pool, "new")
        .await
        .unwrap()
        .is_some());
}
