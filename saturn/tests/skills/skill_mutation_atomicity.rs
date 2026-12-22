//! Structural-file guards on supporting-file mutations, and REST create,
//! update and upload failures that must leave disk and index byte-identical.

use crate::common::{exec, Api};
use crate::support::{fm, post_multipart, rest, row};
use axum::http::StatusCode;
use base64::Engine;
use saturn::db;
use saturn::skills::{self, models::SaturnSidecar, storage};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const FIXTURE: &str = "/api/v1/skills/fixture";

fn seed_skill(root: &Path) {
    storage::ensure_root(root).unwrap();
    let frontmatter = fm("fixture", "Original description");
    let sidecar = SaturnSidecar::default();
    let body = "Original body";
    storage::write_skill(root, "fixture", &frontmatter, body, &sidecar, false).unwrap();
}

#[test]
fn supporting_mutations_reject_normalized_structural_paths_but_allow_nested_files() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    seed_skill(root);
    let md = std::fs::read(storage::skill_md_path(root, "fixture")).unwrap();
    let sidecar = std::fs::read(storage::sidecar_path(root, "fixture")).unwrap();
    let allowed = vec!["md".into(), "yaml".into()];
    for path in [
        "SKILL.md",
        "./SKILL.md",
        ".//./SKILL.md/",
        "_saturn.yaml",
        "./_saturn.yaml",
    ] {
        let files = [json!({"path": path, "content": "replacement"})];
        assert!(
            skills::validate::validate_supporting_file_path(path).is_err(),
            "{path}"
        );
        assert!(
            skills::load::parse_supporting_files(&files, &allowed).is_err(),
            "{path}"
        );
        assert!(
            storage::write_supporting_file(root, "fixture", path, b"replacement").is_err(),
            "{path}"
        );
        assert!(
            storage::delete_supporting_file(root, "fixture", path).is_err(),
            "{path}"
        );
        let staged = [(path, "replacement")];
        let created = storage::write_new_skill_atomically(root, "new", "skill", "sidecar", &staged);
        assert!(created.is_err(), "{path}");
        assert!(!root.join("new").exists(), "{path}");
    }
    assert_eq!(
        std::fs::read(storage::skill_md_path(root, "fixture")).unwrap(),
        md
    );
    assert_eq!(
        std::fs::read(storage::sidecar_path(root, "fixture")).unwrap(),
        sidecar
    );
    for path in ["nested/SKILL.md", "nested/_saturn.yaml", "notes.md"] {
        skills::validate::validate_supporting_file_path(path).unwrap();
        storage::write_supporting_file(root, "fixture", path, b"nested").unwrap();
        storage::delete_supporting_file(root, "fixture", path).unwrap();
    }
    let archive = storage::pack_tar_gz(root, "fixture").unwrap();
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
        let written = storage::write_supporting_file(tmp.path(), "fixture", &alias, b"replacement");
        assert!(written.is_err(), "{name}");
        let deleted = storage::delete_supporting_file(tmp.path(), "fixture", &alias);
        assert!(deleted.is_err(), "{name}");
        assert_eq!(std::fs::read(&original).unwrap(), contents);
    }
}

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

/// App whose skills dir holds the indexed skill `fixture`.
struct RestFixture {
    root: TempDir,
    api: Api,
    pool: SqlitePool,
}

impl RestFixture {
    async fn new(cap: u64) -> Self {
        let (root, api, pool) = rest(|config| config.skills.max_skill_size_bytes = cap).await;
        seed_skill(root.path());
        let indexed = row("fixture", "Original description");
        db::upsert_skill(&pool, &indexed).await.unwrap();
        Self { root, api, pool }
    }

    async fn upload(&self, path: &str, content: &[u8]) -> StatusCode {
        let parts = [
            ("path", None, path.as_bytes()),
            ("content", Some("file.md"), content),
        ];
        let uri = format!("{FIXTURE}/files");
        post_multipart(&self.api, &uri, &parts).await.status
    }

    async fn create(&self, skill: Value) -> StatusCode {
        self.api.post("/api/v1/skills", skill).await.status
    }

    async fn indexed(&self, name: &str) -> Option<db::Skill> {
        db::get_skill(&self.pool, name).await.unwrap()
    }

    async fn contents(&self) -> (DiskContents, Value) {
        let index = self.indexed("fixture").await.unwrap();
        (
            disk_contents(self.root.path()),
            serde_json::to_value(index).unwrap(),
        )
    }
}

#[tokio::test]
async fn rejected_rest_edits_preserve_old_bytes_sidecar_and_index() {
    let fixture = RestFixture::new(512).await;
    let root = fixture.root.path();
    storage::write_supporting_file(root, "fixture", "reference.md", b"original reference").unwrap();
    let before = fixture.contents().await;
    let oversized = json!({"description": "New description", "body": "x".repeat(1024)});
    let reply = fixture.api.put(FIXTURE, oversized).await;
    reply.is(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fixture.contents().await, before);
    for path in ["reference.md", "new/reference.md"] {
        let status = fixture.upload(path, &[b'x'; 1024]).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        assert_eq!(fixture.contents().await, before, "{path}");
    }

    let status = fixture
        .upload("reference.md", b"accepted replacement")
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        storage::read_supporting_file(root, "fixture", "reference.md").unwrap(),
        b"accepted replacement"
    );
    let accepted = json!({"description": "Accepted", "body": "Accepted body"});
    fixture.api.put(FIXTURE, accepted).await.ok();
    let indexed = fixture.indexed("fixture").await.unwrap();
    assert_eq!(indexed.description, "Accepted");
}

#[tokio::test]
async fn rest_update_restores_exact_disk_on_save_and_index_failures() {
    let fixture = RestFixture::new(1024 * 1024).await;
    let rejected = json!({"description": "Rejected", "body": "Rejected body"});
    let sidecar = storage::sidecar_path(fixture.root.path(), "fixture");
    std::fs::remove_file(&sidecar).unwrap();
    let before = fixture.contents().await;
    exec(&fixture.pool, "CREATE TRIGGER reject_skill_update BEFORE UPDATE ON skills BEGIN SELECT RAISE(FAIL, 'injected index failure'); END", &[]).await;
    let reply = fixture.api.put(FIXTURE, rejected.clone()).await;
    reply.is(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
    exec(&fixture.pool, "DROP TRIGGER reject_skill_update", &[]).await;

    std::fs::create_dir(&sidecar).unwrap();
    let preserved = "directory occupying sidecar path";
    std::fs::write(sidecar.join("preserved.txt"), preserved).unwrap();
    let before = fixture.contents().await;
    let reply = fixture.api.put(FIXTURE, rejected).await;
    reply.is(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);

    let blocked = fixture.root.path().join("fixture/blocked.md");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("preserved.md"), "original").unwrap();
    let before = fixture.contents().await;
    let status = fixture.upload("blocked.md", b"rejected").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
}

#[tokio::test]
async fn rest_supporting_routes_reject_structural_aliases_without_mutation() {
    let fixture = RestFixture::new(1024 * 1024).await;
    let before = fixture.contents().await;
    for path in ["SKILL.md", "./SKILL.md", ".//_saturn.yaml", "_saturn.yaml"] {
        let status = fixture.upload(path, b"rejected").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        let reply = fixture.api.delete(&format!("{FIXTURE}/files/{path}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(fixture.contents().await, before, "{path}");
        let status = fixture
            .create(json!({
                "name": "new", "description": "New skill", "body": "Body",
                "files": [{"path": path, "content_base64": "cmVqZWN0ZWQ="}],
            }))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(fixture.contents().await, before, "{path}");
        assert!(fixture.indexed("new").await.is_none(), "{path}");
    }
    let status = fixture.upload("nested/SKILL.md", b"nested body").await;
    assert_eq!(status, StatusCode::CREATED);
    let nested = format!("{FIXTURE}/files/nested/SKILL.md");
    fixture.api.delete(&nested).await.is(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn rest_create_failures_leave_no_payload_archive_or_index() {
    let fixture = RestFixture::new(512).await;
    let before = fixture.contents().await;
    let collision = json!([
        {"path": "node.md", "content_base64": "eA=="},
        {"path": "node.md/child.md", "content_base64": "eQ=="}
    ]);
    for (files, body, expected) in [
        (
            json!([{"path": "reference.md", "content_base64": "not base64!"}]),
            "Body".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (json!([]), "x".repeat(1024), StatusCode::PAYLOAD_TOO_LARGE),
        (
            collision,
            "Body".to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let skill =
            json!({"name": "new", "description": "New skill", "body": body, "files": files});
        assert_eq!(fixture.create(skill).await, expected, "{expected}");
        assert_eq!(fixture.contents().await, before, "{expected}");
        assert!(fixture.indexed("new").await.is_none(), "{expected}");
    }
    exec(&fixture.pool, "CREATE TRIGGER reject_skill_insert BEFORE INSERT ON skills BEGIN SELECT RAISE(FAIL, 'injected index failure'); END", &[]).await;
    let skill = json!({"name": "new", "description": "New skill", "body": "Body"});
    let status = fixture.create(skill).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fixture.contents().await, before);
    assert!(fixture.indexed("new").await.is_none());
}

#[tokio::test]
async fn rest_create_publishes_binary_files_and_last_normalized_duplicate() {
    let fixture = RestFixture::new(512).await;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let binary = [0, 0xff, 0x80, 42];
    let status = fixture
        .create(json!({
            "name": "new", "description": "New skill", "body": "Body",
            "files": [
                {"path": "reference.md", "content_base64": encode(&[b'x'; 1024])},
                {"path": "./reference.md", "content_base64": encode(&binary)},
            ],
        }))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        storage::read_supporting_file(fixture.root.path(), "new", "reference.md").unwrap(),
        binary
    );
    assert!(fixture.indexed("new").await.is_some());
}
