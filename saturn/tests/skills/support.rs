//! Fixtures shared by the skills test binary.

use crate::common::{test_app_with_config, test_config, Api, ToolRig};
use axum::body::Body;
use axum::http::{Method, Request};
use saturn::config::Config;
use saturn::db;
use saturn::skills::index::skill_row_from_parts;
use saturn::skills::models::{Frontmatter, SaturnSidecar};
use saturn::skills::{load, storage};
use saturn::tools::{execute_tool, ToolContext, ToolResult};
use serde_json::Value;
use sqlx::SqlitePool;
use std::path::Path;
use tempfile::TempDir;

pub fn fm(name: &str, description: &str) -> Frontmatter {
    Frontmatter {
        name: Some(name.into()),
        description: Some(description.into()),
        ..Default::default()
    }
}

/// Index row of an ownerless `name`, as a reindex at time 1 builds it.
pub fn row(name: &str, description: &str) -> db::Skill {
    let sidecar = SaturnSidecar::default();
    skill_row_from_parts(name, &fm(name, description), &sidecar, name, 1)
}

/// Writes an ownerless `name` with `body` under `root`.
pub fn write(root: &Path, name: &str, description: &str, body: &str) {
    let sidecar = SaturnSidecar::default();
    storage::write_skill(root, name, &fm(name, description), body, &sidecar, false).unwrap();
}

/// Writes an ownerless `name` under `root` and indexes it.
pub async fn seed(pool: &SqlitePool, root: &Path, name: &str, description: &str, body: &str) {
    write(root, name, description, body);
    db::upsert_skill(pool, &row(name, description))
        .await
        .unwrap();
}

/// App over a fresh skills dir, logged in; `edit` adjusts the config first.
pub async fn rest(edit: impl FnOnce(&mut Config)) -> (TempDir, Api, SqlitePool) {
    let dir = TempDir::new().unwrap();
    let mut config = test_config();
    config.skills.dir = dir.path().display().to_string();
    edit(&mut config);
    let (app, pool) = test_app_with_config(config).await;
    (dir, Api::login(&app, "u").await, pool)
}

/// Multipart POST of `parts`, each `(field, filename, bytes)`.
pub async fn post_multipart(
    api: &Api,
    uri: &str,
    parts: &[(&str, Option<&str>, &[u8])],
) -> crate::common::Reply {
    let mut body = Vec::new();
    for (field, filename, bytes) in parts {
        let disposition = match filename {
            Some(file) => format!("name=\"{field}\"; filename=\"{file}\""),
            None => format!("name=\"{field}\""),
        };
        let head = format!("--boundary\r\nContent-Disposition: form-data; {disposition}\r\n\r\n");
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--boundary--\r\n");
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("Host", "localhost")
        .header("Origin", crate::common::TEST_ORIGIN)
        .header("Cookie", &api.cookie)
        .header("Content-Type", "multipart/form-data; boundary=boundary")
        .body(Body::from(body))
        .unwrap();
    api.send(request).await
}

/// Tool rig over a fresh skills dir with workspace and shared dirs attached.
pub struct SkillRig {
    pub tools: ToolRig,
    pub skills: TempDir,
    pub workspace: TempDir,
    pub shared: TempDir,
}

impl SkillRig {
    pub fn new(pool: &SqlitePool, edit: impl FnOnce(&mut Config)) -> Self {
        let skills = TempDir::new().unwrap();
        let shared = TempDir::new().unwrap();
        std::fs::create_dir_all(shared.path().join("canvas-skills")).unwrap();
        let mut config = test_config();
        config.skills.dir = skills.path().display().to_string();
        edit(&mut config);
        Self {
            tools: ToolRig::with_config(pool, config),
            skills,
            workspace: TempDir::new().unwrap(),
            shared,
        }
    }

    pub fn ctx<'a>(&'a self, agent_id: &'a str) -> ToolContext<'a> {
        ToolContext {
            workspace_dir: Some(self.workspace.path()),
            shared_dir: Some(self.shared.path()),
            ..self.tools.ctx(agent_id)
        }
    }

    pub async fn run(&self, agent_id: &str, tool: &str, args: Value) -> ToolResult {
        execute_tool(&self.ctx(agent_id), tool, &args).await
    }

    /// Body of the authored skill `name` as stored on disk.
    pub fn body(&self, name: &str) -> String {
        load::read_and_parse(self.skills.path(), name)
            .unwrap_or_else(|_| panic!("failed to read authored skill '{name}'"))
            .body
    }
}
