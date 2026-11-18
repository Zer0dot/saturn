use crate::common;

use axum::http::{Method, StatusCode};
use saturn::db;
use saturn::skills::fork::{fork_skill, ForkError, ForkRequest};
use saturn::skills::{self, models::Frontmatter, models::SaturnSidecar, storage};
use std::path::Path;
use tempfile::TempDir;
use tower::ServiceExt;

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

/// Writes and indexes `name` as created on `canvas` by a new agent; returns
/// that agent's id.
async fn seed(pool: &db::SqlitePool, root: &Path, name: &str, canvas: &str) -> String {
    let owner = common::create_test_agent(pool, name, None).await.id;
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

fn parse(root: &Path, name: &str) -> skills::ParsedSkill {
    skills::parse_skill_md(&storage::read_skill_md(root, name).unwrap()).unwrap()
}

fn read(root: &Path, name: &str, path: &str) -> Vec<u8> {
    std::fs::read(storage::skill_dir(root, name).join(path)).unwrap()
}

#[tokio::test]
async fn fork_copies_body_and_files_under_new_name_with_fresh_provenance() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let source_md = read(tmp.path(), "release", "SKILL.md");
    let source_sidecar = read(tmp.path(), "release", "_saturn.yaml");
    let forker = common::create_test_agent(&pool, "Forker", None).await.id;
    let allowed = extensions();

    let row = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "release-copy", Some(forker.as_str()), &allowed),
    )
    .await
    .unwrap();

    assert_eq!(row.name, "release-copy");
    assert_eq!(row.created_by_agent_id.as_deref(), Some(forker.as_str()));
    assert!(row.created_at > 9);
    let indexed = db::get_skill(&pool, "release-copy").await.unwrap().unwrap();
    assert_eq!(indexed.description, "release procedure");
    assert_eq!(indexed.when_to_use.as_deref(), Some("When releasing"));
    assert!(indexed.disable_model_invocation);
    assert_eq!(
        indexed.created_by_agent_id.as_deref(),
        Some(forker.as_str())
    );
    assert_eq!(
        db::skill_canvas(&pool, "release-copy")
            .await
            .unwrap()
            .as_deref(),
        Some("default")
    );

    let parsed = parse(tmp.path(), "release-copy");
    assert_eq!(parsed.frontmatter.name.as_deref(), Some("release-copy"));
    assert_eq!(parsed.body, "Run $subject twice.\n");
    let sidecar = storage::read_sidecar(tmp.path(), "release-copy")
        .unwrap()
        .unwrap();
    assert_eq!(
        sidecar.created_by_agent_id.as_deref(),
        Some(forker.as_str())
    );
    assert_eq!(sidecar.created_at, row.created_at);
    assert_eq!(sidecar.forked_from.as_deref(), Some("release"));
    let mut files = storage::list_supporting_files(tmp.path(), "release-copy").unwrap();
    files.sort();
    assert_eq!(
        files,
        vec![
            ("examples/notes.md".to_string(), 12),
            ("reference.txt".to_string(), 9)
        ]
    );
    assert_eq!(
        read(tmp.path(), "release-copy", "examples/notes.md"),
        b"nested notes"
    );

    assert_eq!(read(tmp.path(), "release", "SKILL.md"), source_md);
    assert_eq!(read(tmp.path(), "release", "_saturn.yaml"), source_sidecar);
}

#[tokio::test]
async fn operator_fork_has_no_owner() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let allowed = extensions();

    let row = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "mine", None, &allowed),
    )
    .await
    .unwrap();

    assert_eq!(row.created_by_agent_id, None);
    let sidecar = storage::read_sidecar(tmp.path(), "mine").unwrap().unwrap();
    assert_eq!(sidecar.created_by_agent_id, None);
}

#[tokio::test]
async fn fork_onto_an_existing_name_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let deploy_owner = seed(&pool, tmp.path(), "deploy", "default").await;
    let before = read(tmp.path(), "deploy", "SKILL.md");
    let allowed = extensions();

    let error = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "deploy", None, &allowed),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, ForkError::NameTaken(ref n) if n == "deploy"),
        "{error}"
    );
    assert_eq!(read(tmp.path(), "deploy", "SKILL.md"), before);
    let row = db::get_skill(&pool, "deploy").await.unwrap().unwrap();
    assert_eq!(
        row.created_by_agent_id.as_deref(),
        Some(deploy_owner.as_str())
    );
}

#[tokio::test]
async fn fork_onto_a_name_claimed_elsewhere_writes_no_files() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let claimed = skills::index::skill_row_from_parts(
        "pending",
        &Frontmatter {
            name: Some("pending".into()),
            description: Some("Mid-create on another canvas".into()),
            ..Default::default()
        },
        &SaturnSidecar::default(),
        "pending",
        1,
    );
    assert!(db::claim_skill(&pool, &claimed, "other").await.unwrap());
    let allowed = extensions();

    let error = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "pending", None, &allowed),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, ForkError::NameTaken(_)), "{error}");
    assert!(!storage::skill_dir(tmp.path(), "pending").exists());
    assert_eq!(
        db::skill_canvas(&pool, "pending").await.unwrap().as_deref(),
        Some("other")
    );
}

#[tokio::test]
async fn failed_write_gives_the_claimed_name_back() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    // An unindexed directory: the claim succeeds, the no-replace publish fails.
    std::fs::create_dir_all(storage::skill_dir(tmp.path(), "stray")).unwrap();
    std::fs::write(
        storage::skill_dir(tmp.path(), "stray").join("keep.md"),
        b"x",
    )
    .unwrap();
    let allowed = extensions();

    let error = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "stray", None, &allowed),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, ForkError::NameTaken(_)), "{error}");
    assert!(db::get_skill(&pool, "stray").await.unwrap().is_none());
    assert_eq!(read(tmp.path(), "stray", "keep.md"), b"x");
    assert!(!storage::skill_dir(tmp.path(), "stray")
        .join("SKILL.md")
        .exists());
}

#[tokio::test]
async fn missing_or_unindexed_source_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    storage::write_skill(
        tmp.path(),
        "unindexed",
        &Frontmatter {
            name: Some("unindexed".into()),
            description: Some("On disk only".into()),
            ..Default::default()
        },
        "body",
        &SaturnSidecar::default(),
        false,
    )
    .unwrap();
    let ghost = skills::index::skill_row_from_parts(
        "ghost",
        &Frontmatter {
            name: Some("ghost".into()),
            description: Some("Indexed, files gone".into()),
            ..Default::default()
        },
        &SaturnSidecar::default(),
        "ghost",
        1,
    );
    assert!(db::claim_skill(&pool, &ghost, "default").await.unwrap());
    let allowed = extensions();

    for source in ["absent", "unindexed", "ghost", "../release"] {
        let error = fork_skill(&pool, tmp.path(), &request(source, "copy", None, &allowed))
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
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let md_only = vec!["md".to_string()];
    let allowed = extensions();

    let invalid_name = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "Bad_Name", None, &allowed),
    )
    .await
    .unwrap_err();
    let denied_extension = fork_skill(
        &pool,
        tmp.path(),
        &request("release", "copy", None, &md_only),
    )
    .await
    .unwrap_err();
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
    let dir = TempDir::new().unwrap();
    let store = dir.path().join("user.db");
    let mut config = common::test_config();
    config.skills.dir = tmp.path().display().to_string();
    let (_, a) = common::test_app_on_user_store(config.clone(), dir.path(), &store, "a").await;
    let (_, b) = common::test_app_on_user_store(config, dir.path(), &store, "b").await;
    seed(&a.pool, tmp.path(), "release", "a").await;
    seed(&a.pool, tmp.path(), "deploy", "a").await;
    let allowed = extensions();

    let fork = |pool: db::SqlitePool, source: &'static str, canvas: &'static str| {
        let root = tmp.path().to_path_buf();
        let allowed = allowed.clone();
        async move {
            let mut request = request(source, "shared", None, &allowed);
            request.canvas_id = canvas;
            fork_skill(&pool, &root, &request).await
        }
    };
    let (first, second) = tokio::join!(
        tokio::spawn(fork(a.pool.clone(), "release", "a")),
        tokio::spawn(fork(b.pool.clone(), "deploy", "b")),
    );
    let results = [first.unwrap(), second.unwrap()];

    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(
        winners.len(),
        1,
        "{:?}",
        results
            .iter()
            .map(|r| r.as_ref().err().map(ToString::to_string))
            .collect::<Vec<_>>()
    );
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
    assert_eq!(
        db::skill_canvas(&b.pool, "shared")
            .await
            .unwrap()
            .as_deref(),
        Some(expected)
    );
}

#[tokio::test]
async fn fork_from_another_canvas_is_stamped_with_the_forking_canvas() {
    let tmp = TempDir::new().unwrap();
    let dir = TempDir::new().unwrap();
    let store = dir.path().join("user.db");
    let mut config = common::test_config();
    config.skills.dir = tmp.path().display().to_string();
    let (_, a) = common::test_app_on_user_store(config.clone(), dir.path(), &store, "a").await;
    let (_, b) = common::test_app_on_user_store(config, dir.path(), &store, "b").await;
    seed(&a.pool, tmp.path(), "release", "a").await;
    let forker = common::create_test_agent(&b.pool, "Forker", None).await.id;
    let allowed = extensions();
    let mut on_b = request("release", "release-b", Some(&forker), &allowed);
    on_b.canvas_id = "b";

    fork_skill(&b.pool, tmp.path(), &on_b).await.unwrap();

    assert_eq!(
        db::skill_canvas(&a.pool, "release-b")
            .await
            .unwrap()
            .as_deref(),
        Some("b")
    );
    assert_eq!(
        db::skill_canvas(&a.pool, "release")
            .await
            .unwrap()
            .as_deref(),
        Some("a")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_releases_the_source_lock_before_waiting_for_the_target() {
    let tmp = TempDir::new().unwrap();
    let pool = common::test_pool().await;
    seed(&pool, tmp.path(), "release", "default").await;
    let target = storage::skill_lock(tmp.path(), "copy");
    let held = target.clone().lock_owned().await;
    let idle = std::sync::Arc::strong_count(&target);
    let root = tmp.path().to_path_buf();
    let task_pool = pool.clone();
    let fork = tokio::spawn(async move {
        let allowed = extensions();
        fork_skill(
            &task_pool,
            &root,
            &request("release", "copy", None, &allowed),
        )
        .await
    });

    // The fork holds its own handle on the target lock once it waits for it.
    common::wait_until(
        "fork waits for the target lock",
        common::WAIT_DEADLINE,
        || {
            let waiting = std::sync::Arc::strong_count(&target) > idle;
            async move { waiting }
        },
    )
    .await;
    assert!(storage::skill_lock(tmp.path(), "release")
        .try_lock()
        .is_ok());

    drop(held);
    fork.await.unwrap().unwrap();
    assert!(storage::skill_dir(tmp.path(), "copy")
        .join("SKILL.md")
        .exists());
}

#[tokio::test]
async fn rest_fork_publishes_an_operator_owned_copy() {
    let tmp = TempDir::new().unwrap();
    let mut config = common::test_config();
    config.skills.dir = tmp.path().display().to_string();
    let (app, pool) = common::test_app_with_config(config).await;
    let cookie = common::make_test_cookie(&app, "operator").await.unwrap();
    seed(&pool, tmp.path(), "release", "default").await;
    let fork = |source: &str, body: serde_json::Value| {
        let app = app.clone();
        let request = common::json_req(
            Method::POST,
            &format!("/api/v1/skills/{source}/fork"),
            &cookie,
            &body,
        );
        async move { app.oneshot(request).await.unwrap() }
    };

    let response = fork("release", serde_json::json!({"name": "release-ops"})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let summary = common::body_json(response).await;
    assert_eq!(summary["name"], "release-ops");
    assert_eq!(summary["description"], "release procedure");
    assert!(summary["created_by_agent_id"].is_null());
    let response = app
        .clone()
        .oneshot(common::get_req("/api/v1/skills/release-ops", &cookie))
        .await
        .unwrap();
    let detail = common::body_json(response).await;
    assert_eq!(detail["body"], "Run $subject twice.\n");
    assert_eq!(detail["files"].as_array().unwrap().len(), 2);

    let cases = [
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
    ];
    for (source, name, status, code) in cases {
        let response = fork(source, serde_json::json!({"name": name})).await;
        assert_eq!(response.status(), status, "{source} -> {name}");
        assert_eq!(common::body_json(response).await["code"], code);
    }
    let summary = db::get_skill(&pool, "release-ops").await.unwrap().unwrap();
    assert_eq!(summary.created_by_agent_id, None);
}
