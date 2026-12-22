//! `skills::fork::fork_skill` and `POST /skills/{name}/fork`: fresh
//! provenance, name claims, cross-canvas forks and lock order.

use crate::common::{
    create_test_agent, test_app_on_user_store, test_config, test_pool, wait_until, WAIT_DEADLINE,
};
use crate::support::{rest, row, write};
use axum::http::StatusCode;
use saturn::db;
use saturn::skills::fork::{fork_skill, ForkError, ForkRequest};
use saturn::skills::{self, models::Frontmatter, models::SaturnSidecar, storage};
use serde_json::json;
use sqlx::SqlitePool;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const CAP: u64 = 1024 * 1024;

fn extensions() -> Vec<String> {
    vec!["md".into(), "txt".into()]
}

fn request<'a>(
    source: &'a str,
    name: &'a str,
    owner: Option<&'a str>,
    allowed: &'a [String],
) -> ForkRequest<'a> {
    ForkRequest {
        source,
        name,
        owner,
        canvas_id: "default",
        allowed_extensions: allowed,
        max_size_bytes: CAP,
    }
}

/// Forks `source` to `name` on the default canvas with the default rules.
async fn fork_to(
    pool: &SqlitePool,
    root: &Path,
    source: &str,
    name: &str,
    owner: Option<&str>,
) -> Result<db::Skill, ForkError> {
    let allowed = extensions();
    fork_skill(pool, root, &request(source, name, owner, &allowed)).await
}

/// Writes and indexes `name` as created on `canvas` by a new agent; returns
/// that agent's id.
async fn seed_owned_on(pool: &SqlitePool, root: &Path, name: &str, canvas: &str) -> String {
    let owner = create_test_agent(pool, name, None).await.id;
    storage::ensure_root(root).unwrap();
    let fm = Frontmatter {
        name: Some(name.into()),
        description: Some(format!("{name} procedure")),
        when_to_use: Some("When releasing".into()),
        disable_model_invocation: Some(true),
        ..Default::default()
    };
    let sidecar = SaturnSidecar {
        created_by_agent_id: Some(owner.clone()),
        created_at: 7,
        updated_at: 9,
        ..Default::default()
    };
    storage::write_skill(root, name, &fm, "Run $subject twice.\n", &sidecar, false).unwrap();
    storage::write_supporting_file(root, name, "examples/notes.md", b"nested notes").unwrap();
    storage::write_supporting_file(root, name, "reference.txt", b"reference").unwrap();
    let row = skills::index::skill_row_from_parts(name, &fm, &sidecar, name, 9);
    assert!(db::claim_skill(pool, &row, canvas).await.unwrap());
    owner
}

/// A fresh root and pool with `release` seeded on the default canvas.
async fn fixture() -> (TempDir, SqlitePool) {
    let tmp = TempDir::new().unwrap();
    let pool = test_pool().await;
    seed_owned_on(&pool, tmp.path(), "release", "default").await;
    (tmp, pool)
}

fn parse(root: &Path, name: &str) -> skills::ParsedSkill {
    skills::parse_skill_md(&storage::read_skill_md(root, name).unwrap()).unwrap()
}

fn read(root: &Path, name: &str, path: &str) -> Vec<u8> {
    std::fs::read(storage::skill_dir(root, name).join(path)).unwrap()
}

async fn canvas(pool: &SqlitePool, name: &str) -> Option<String> {
    db::skill_canvas(pool, name).await.unwrap()
}

#[tokio::test]
async fn fork_copies_body_and_files_under_new_name_with_fresh_provenance() {
    let (tmp, pool) = fixture().await;
    let root = tmp.path();
    let source_md = read(root, "release", "SKILL.md");
    let source_sidecar = read(root, "release", "_saturn.yaml");
    let forker = create_test_agent(&pool, "Forker", None).await.id;
    let forker = Some(forker.as_str());

    let row = fork_to(&pool, root, "release", "release-copy", forker)
        .await
        .unwrap();

    assert_eq!(row.name, "release-copy");
    assert_eq!(row.created_by_agent_id.as_deref(), forker);
    assert!(row.created_at > 9);
    let indexed = db::get_skill(&pool, "release-copy").await.unwrap().unwrap();
    assert_eq!(indexed.description, "release procedure");
    assert_eq!(indexed.when_to_use.as_deref(), Some("When releasing"));
    assert!(indexed.disable_model_invocation);
    assert_eq!(indexed.created_by_agent_id.as_deref(), forker);
    assert_eq!(
        canvas(&pool, "release-copy").await.as_deref(),
        Some("default")
    );

    let parsed = parse(root, "release-copy");
    assert_eq!(parsed.frontmatter.name.as_deref(), Some("release-copy"));
    assert_eq!(parsed.body, "Run $subject twice.\n");
    let sidecar = storage::read_sidecar(root, "release-copy")
        .unwrap()
        .unwrap();
    assert_eq!(sidecar.created_by_agent_id.as_deref(), forker);
    assert_eq!(sidecar.created_at, row.created_at);
    assert_eq!(sidecar.forked_from.as_deref(), Some("release"));
    let mut files = storage::list_supporting_files(root, "release-copy").unwrap();
    files.sort();
    let expected = [("examples/notes.md", 12), ("reference.txt", 9)];
    assert_eq!(files, expected.map(|(path, size)| (path.to_string(), size)));
    assert_eq!(
        read(root, "release-copy", "examples/notes.md"),
        b"nested notes"
    );

    assert_eq!(read(root, "release", "SKILL.md"), source_md);
    assert_eq!(read(root, "release", "_saturn.yaml"), source_sidecar);
}

#[tokio::test]
async fn operator_fork_has_no_owner() {
    let (tmp, pool) = fixture().await;

    let row = fork_to(&pool, tmp.path(), "release", "mine", None)
        .await
        .unwrap();

    assert_eq!(row.created_by_agent_id, None);
    let sidecar = storage::read_sidecar(tmp.path(), "mine").unwrap().unwrap();
    assert_eq!(sidecar.created_by_agent_id, None);
}

#[tokio::test]
async fn fork_onto_an_existing_name_changes_nothing() {
    let (tmp, pool) = fixture().await;
    let deploy_owner = seed_owned_on(&pool, tmp.path(), "deploy", "default").await;
    let before = read(tmp.path(), "deploy", "SKILL.md");

    let error = fork_to(&pool, tmp.path(), "release", "deploy", None)
        .await
        .unwrap_err();

    assert!(
        matches!(error, ForkError::NameTaken(ref n) if n == "deploy"),
        "{error}"
    );
    assert_eq!(read(tmp.path(), "deploy", "SKILL.md"), before);
    let row = db::get_skill(&pool, "deploy").await.unwrap().unwrap();
    let owner = row.created_by_agent_id.as_deref();
    assert_eq!(owner, Some(deploy_owner.as_str()));
}

#[tokio::test]
async fn fork_onto_a_name_claimed_elsewhere_writes_no_files() {
    let (tmp, pool) = fixture().await;
    let claimed = row("pending", "Mid-create on another canvas");
    assert!(db::claim_skill(&pool, &claimed, "other").await.unwrap());

    let error = fork_to(&pool, tmp.path(), "release", "pending", None)
        .await
        .unwrap_err();

    assert!(matches!(error, ForkError::NameTaken(_)), "{error}");
    assert!(!storage::skill_dir(tmp.path(), "pending").exists());
    assert_eq!(canvas(&pool, "pending").await.as_deref(), Some("other"));
}

#[tokio::test]
async fn failed_write_gives_the_claimed_name_back() {
    let (tmp, pool) = fixture().await;
    // An unindexed directory: the claim succeeds, the no-replace publish fails.
    let stray = storage::skill_dir(tmp.path(), "stray");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("keep.md"), b"x").unwrap();

    let error = fork_to(&pool, tmp.path(), "release", "stray", None)
        .await
        .unwrap_err();

    assert!(matches!(error, ForkError::NameTaken(_)), "{error}");
    assert!(db::get_skill(&pool, "stray").await.unwrap().is_none());
    assert_eq!(read(tmp.path(), "stray", "keep.md"), b"x");
    assert!(!stray.join("SKILL.md").exists());
}

#[tokio::test]
async fn missing_or_unindexed_source_is_not_found() {
    let (tmp, pool) = fixture().await;
    write(tmp.path(), "unindexed", "On disk only", "body");
    let ghost = row("ghost", "Indexed, files gone");
    assert!(db::claim_skill(&pool, &ghost, "default").await.unwrap());

    for source in ["absent", "unindexed", "ghost", "../release"] {
        let error = fork_to(&pool, tmp.path(), source, "copy", None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ForkError::SourceNotFound(_)),
            "{source}: {error}"
        );
    }
    assert!(db::get_skill(&pool, "copy").await.unwrap().is_none());
    assert!(!storage::skill_dir(tmp.path(), "copy").exists());
}

#[tokio::test]
async fn copy_breaking_this_canvas_rules_is_rejected_before_claiming() {
    let (tmp, pool) = fixture().await;
    let md_only = vec!["md".to_string()];
    let allowed = extensions();

    let invalid_name = fork_to(&pool, tmp.path(), "release", "Bad_Name", None)
        .await
        .unwrap_err();
    let denied = request("release", "copy", None, &md_only);
    let denied_extension = fork_skill(&pool, tmp.path(), &denied).await.unwrap_err();
    let mut small = request("release", "copy", None, &allowed);
    small.max_size_bytes = 64;
    let too_large = fork_skill(&pool, tmp.path(), &small).await.unwrap_err();

    assert!(
        matches!(invalid_name, ForkError::InvalidName(_)),
        "{invalid_name}"
    );
    assert!(
        matches!(denied_extension, ForkError::Invalid(_)),
        "{denied_extension}"
    );
    assert!(
        matches!(too_large, ForkError::TooLarge { cap: 64, .. }),
        "{too_large}"
    );
    assert!(db::get_skill(&pool, "copy").await.unwrap().is_none());
    assert!(!storage::skill_dir(tmp.path(), "copy").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_forks_to_one_name_publish_exactly_one_copy() {
    let tmp = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let store = store_dir.path().join("user.db");
    let mut config = test_config();
    config.skills.dir = tmp.path().display().to_string();
    let (_, a) = test_app_on_user_store(config.clone(), store_dir.path(), &store, "a").await;
    let (_, b) = test_app_on_user_store(config, store_dir.path(), &store, "b").await;
    seed_owned_on(&a.pool, tmp.path(), "release", "a").await;
    seed_owned_on(&a.pool, tmp.path(), "deploy", "a").await;

    let fork_on = |pool: SqlitePool, source: &'static str, canvas: &'static str| {
        let root = tmp.path().to_path_buf();
        async move {
            let allowed = extensions();
            let mut request = request(source, "shared", None, &allowed);
            request.canvas_id = canvas;
            fork_skill(&pool, &root, &request).await
        }
    };
    let (first, second) = tokio::join!(
        tokio::spawn(fork_on(a.pool.clone(), "release", "a")),
        tokio::spawn(fork_on(b.pool.clone(), "deploy", "b")),
    );
    let results = [first.unwrap(), second.unwrap()];

    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    let errors: Vec<_> = results.iter().map(|r| r.as_ref().err()).collect();
    assert_eq!(winners.len(), 1, "{errors:?}");
    assert!(results
        .iter()
        .any(|r| matches!(r, Err(ForkError::NameTaken(_)))));
    let winner = winners[0];
    let parsed = parse(tmp.path(), "shared");
    let expected = if winner.description == "release procedure" {
        "a"
    } else {
        "b"
    };
    assert_eq!(
        parsed.frontmatter.description.as_deref(),
        Some(winner.description.as_str())
    );
    assert_eq!(canvas(&b.pool, "shared").await.as_deref(), Some(expected));
}

#[tokio::test]
async fn fork_from_another_canvas_is_stamped_with_the_forking_canvas() {
    let tmp = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let store = store_dir.path().join("user.db");
    let mut config = test_config();
    config.skills.dir = tmp.path().display().to_string();
    let (_, a) = test_app_on_user_store(config.clone(), store_dir.path(), &store, "a").await;
    let (_, b) = test_app_on_user_store(config, store_dir.path(), &store, "b").await;
    seed_owned_on(&a.pool, tmp.path(), "release", "a").await;
    let forker = create_test_agent(&b.pool, "Forker", None).await.id;
    let allowed = extensions();
    let mut on_b = request("release", "release-b", Some(&forker), &allowed);
    on_b.canvas_id = "b";

    fork_skill(&b.pool, tmp.path(), &on_b).await.unwrap();

    assert_eq!(canvas(&a.pool, "release-b").await.as_deref(), Some("b"));
    assert_eq!(canvas(&a.pool, "release").await.as_deref(), Some("a"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_releases_the_source_lock_before_waiting_for_the_target() {
    let (tmp, pool) = fixture().await;
    let target = storage::skill_lock(tmp.path(), "copy");
    let held = target.clone().lock_owned().await;
    let idle = Arc::strong_count(&target);
    let root = tmp.path().to_path_buf();
    let task_pool = pool.clone();
    let forking =
        tokio::spawn(async move { fork_to(&task_pool, &root, "release", "copy", None).await });

    // The fork holds its own handle on the target lock once it waits for it.
    wait_until("fork waits for the target lock", WAIT_DEADLINE, || {
        let waiting = Arc::strong_count(&target) > idle;
        async move { waiting }
    })
    .await;
    let source = storage::skill_lock(tmp.path(), "release");
    assert!(source.try_lock().is_ok());

    drop(held);
    forking.await.unwrap().unwrap();
    let copy = storage::skill_dir(tmp.path(), "copy");
    assert!(copy.join("SKILL.md").exists());
}

#[tokio::test]
async fn rest_fork_publishes_an_operator_owned_copy() {
    let (dir, api, pool) = rest(|_| {}).await;
    seed_owned_on(&pool, dir.path(), "release", "default").await;

    let reply = api
        .post(
            "/api/v1/skills/release/fork",
            json!({"name": "release-ops"}),
        )
        .await;
    let summary = reply.is(StatusCode::CREATED);
    assert_eq!(summary["name"], "release-ops");
    assert_eq!(summary["description"], "release procedure");
    assert!(summary["created_by_agent_id"].is_null());
    let detail = api.get("/api/v1/skills/release-ops").await.ok();
    assert_eq!(detail["body"], "Run $subject twice.\n");
    assert_eq!(detail["files"].as_array().unwrap().len(), 2);

    for (source, name, status, code) in [
        (
            "release",
            "release-ops",
            StatusCode::CONFLICT,
            "skill_exists",
        ),
        ("absent", "other-copy", StatusCode::NOT_FOUND, "not_found"),
        (
            "release",
            "Not A Name",
            StatusCode::BAD_REQUEST,
            "invalid_name",
        ),
    ] {
        let uri = format!("/api/v1/skills/{source}/fork");
        let reply = api.post(&uri, json!({"name": name})).await;
        assert_eq!(reply.status, status, "{source} -> {name}");
        assert_eq!(reply.body["code"], code, "{source} -> {name}");
    }
    let summary = db::get_skill(&pool, "release-ops").await.unwrap().unwrap();
    assert_eq!(summary.created_by_agent_id, None);
}
