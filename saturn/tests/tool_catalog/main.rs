//! Package publication, scoped pins and local discovery through the catalog APIs.
#![cfg(target_os = "linux")]
use saturn::{
    config::{BashConfig, DatabaseConfig},
    db::user_store,
    tool_catalog::*,
    tools::{protected::ProtectedPaths, sandbox::SandboxPolicy},
};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
};
use tempfile::tempdir;
const OWNER: Actor<'static> = Actor::Agent("owner");

async fn pool(root: &Path, id: &str, store: bool) -> SqlitePool {
    let db = DatabaseConfig {
        path: root.join(format!("{id}.db")).to_string_lossy().into_owned(),
        ..Default::default()
    };
    let path = root.join("shared.db");
    let pool = user_store::open(&db, store.then(|| path.to_str().unwrap()), id)
        .await
        .unwrap();
    sqlx::query("INSERT OR IGNORE INTO agents(id,title,created_at,last_activity) VALUES ('owner','Owner',0,0)").execute(&pool).await.unwrap();
    pool
}
fn manifest(name: &str) -> Value {
    json!({"version":1,"name":name,"description":"Compare photos","entrypoint":"app","requirements":{"platform":"linux","dependencies":[]},"input_schema":{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"],"additionalProperties":false},"output_schema":{"type":"array","items":{"type":"string"}}})
}
fn write_package(root: &Path, name: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("app"),
        "synthetic fixture, not an executable format",
    )
    .unwrap();
    fs::set_permissions(dir.join("app"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join("tool.json"),
        serde_json::to_vec(&manifest(name)).unwrap(),
    )
    .unwrap();
}
async fn publish(
    pool: &SqlitePool,
    root: &Path,
    dir: &str,
    parent: Option<&str>,
) -> Result<ToolSummary, String> {
    save(
        pool,
        OWNER,
        &BashConfig::default(),
        &SandboxPolicy::default(),
        &ProtectedPaths::default(),
        root,
        Path::new(dir),
        parent,
    )
    .await
}
async fn expire(pool: &SqlitePool, name: &str) {
    sqlx::query("UPDATE tool_packages SET idle_since=unixepoch()-14*86400 WHERE name=?")
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
}
#[tokio::test]
async fn shared_packages_rank_by_local_calls_and_fork_without_redirecting_the_original() {
    let root = tempdir().unwrap();
    let root = root.path();
    let a = pool(root, "a", true).await;
    let b = pool(root, "b", true).await;
    let c = pool(root, "c", true).await;
    write_package(root, "alpha");
    write_package(root, "beta");
    let alpha = publish(&a, root, "alpha", None).await.unwrap();
    let beta = publish(&a, root, "beta", None).await.unwrap();
    fs::write(root.join("beta/app"), "changed").unwrap();
    assert!(publish(&a, root, "beta", None).await.is_err());
    let call = resolve(&b, "beta").await.unwrap();
    assert_eq!(call.package.revision, beta.revision);
    assert_ne!(
        call.package
            .files
            .iter()
            .find(|f| f.path == "app")
            .unwrap()
            .bytes,
        b"changed"
    );
    call.finish(&b, true).await.unwrap();
    assert_eq!(browse(&b, "photos", 1).await.unwrap()[0].name, "beta");
    assert_eq!(browse(&a, "photos", 1).await.unwrap()[0].name, "alpha");
    assert_eq!(browse(&a, "beta photos", 1).await.unwrap()[0].name, "beta");
    assert!(browse(&c, "unrelated", 4).await.unwrap().is_empty());
    write_package(root, "mixed");
    let fork = publish(&b, root, "mixed", Some("alpha")).await.unwrap();
    assert_eq!(
        browse(&c, "mixed", 1).await.unwrap()[0]
            .fork_revision
            .as_ref(),
        Some(&alpha.revision)
    );
    change_pin(&b, "b", OWNER, PinAction::Attach("alpha"))
        .await
        .unwrap();
    assert!(change_pin(
        &b,
        "b",
        OWNER,
        PinAction::Swap {
            from: "alpha",
            to: "beta"
        }
    )
    .await
    .is_err());
    change_pin(
        &b,
        "b",
        OWNER,
        PinAction::Swap {
            from: "alpha",
            to: "mixed",
        },
    )
    .await
    .unwrap();
    assert_eq!(
        pins(&b, "b", "owner").await.unwrap()[0].revision,
        fork.revision
    );
    assert!(pins(&c, "c", "owner").await.unwrap().is_empty());
    assert_eq!(
        resolve(&b, "alpha").await.unwrap().package.revision,
        alpha.revision
    );
}
#[tokio::test]
async fn final_detach_and_validated_completion_renew_expiry_but_failed_calls_and_search_do_not() {
    let root = tempdir().unwrap();
    let root = root.path();
    let a = pool(root, "a", true).await;
    let b = pool(root, "b", true).await;
    write_package(root, "alpha");
    publish(&a, root, "alpha", None).await.unwrap();
    change_pin(&a, "a", OWNER, PinAction::Attach("alpha"))
        .await
        .unwrap();
    change_pin(&b, "b", OWNER, PinAction::Attach("alpha"))
        .await
        .unwrap();
    expire(&a, "alpha").await;
    assert!(change_pin(&a, "a", OWNER, PinAction::Detach("alpha"))
        .await
        .unwrap());
    assert_eq!(reclaim(&a).await.unwrap(), 0);
    let old: bool = sqlx::query_scalar(
        "SELECT idle_since<=unixepoch()-14*86400 FROM tool_packages WHERE name='alpha'",
    )
    .fetch_one(&a)
    .await
    .unwrap();
    assert!(old);
    assert_eq!(browse(&a, "alpha", 1).await.unwrap().len(), 1);
    assert!(change_pin(&b, "b", OWNER, PinAction::Detach("alpha"))
        .await
        .unwrap());
    let running = resolve(&a, "alpha").await.unwrap();
    expire(&b, "alpha").await;
    assert_eq!(reclaim(&b).await.unwrap(), 0);
    assert!(browse(&b, "alpha", 1).await.unwrap().is_empty());
    running.finish(&a, true).await.unwrap();
    resolve(&b, "alpha")
        .await
        .unwrap()
        .finish(&b, false)
        .await
        .unwrap();
    assert_eq!(browse(&b, "alpha", 1).await.unwrap().len(), 1);
    expire(&a, "alpha").await;
    assert!(resolve(&b, "alpha").await.is_err());
    assert!(change_pin(&b, "b", OWNER, PinAction::Attach("alpha"))
        .await
        .is_err());
    sqlx::query("UPDATE tool_packages SET protected_until=unixepoch() WHERE name='alpha'")
        .execute(&b)
        .await
        .unwrap();
    assert_eq!(reclaim(&b).await.unwrap(), 1);
    assert!(publish(&b, root, "alpha", None).await.is_err());
    assert_eq!(reclaim(&a).await.unwrap(), 0);
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.tool_local_uses")
        .fetch_one(&a)
        .await
        .unwrap();
    assert_eq!(seen, 0);
}
#[tokio::test]
async fn publishing_rejects_links_special_files_protected_descendants_and_oversize_members() {
    let root = tempdir().unwrap();
    let root = root.path();
    let pool = pool(root, "a", false).await;
    write_package(root, "alpha");
    let dir = root.join("alpha");
    let secret = root.join("private");
    fs::write(&secret, "synthetic").unwrap();
    symlink(&dir, root.join("alias")).unwrap();
    assert!(publish(&pool, root, "alias", None).await.is_err());
    symlink(&secret, dir.join("leaf")).unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    fs::remove_file(dir.join("leaf")).unwrap();
    fs::hard_link(&secret, dir.join("leaf")).unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    fs::remove_file(dir.join("leaf")).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    drop(socket);
    fs::remove_file(dir.join("sock")).unwrap();
    fs::File::create(dir.join("large"))
        .unwrap()
        .set_len(8 * 1024 * 1024 + 1)
        .unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    fs::remove_file(dir.join("large")).unwrap();
    let protected = ProtectedPaths::from_config(&[dir.join("app").to_string_lossy().into_owned()]);
    assert!(save(
        &pool,
        OWNER,
        &BashConfig::default(),
        &SandboxPolicy::default(),
        &protected,
        root,
        &dir,
        None
    )
    .await
    .is_err());
    let declared = manifest("alpha");
    let mut bad = declared.clone();
    bad["input_schema"]["$ref"] = json!("https://invalid.example/schema");
    fs::write(dir.join("tool.json"), bad.to_string()).unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    fs::write(dir.join("tool.json"), declared.to_string()).unwrap();
    let tool = publish(&pool, root, "alpha", None).await.unwrap();
    assert!(validate_value(&tool.input_schema, &json!({"count":2})).is_ok());
    assert!(validate_value(&tool.input_schema, &json!({"count":2,"extra":true})).is_err());
}

proptest::proptest! {
    #[test]
    fn arrays_validate_each_item_and_preserve_objects_with_no_additional_fields(numbers in proptest::collection::vec(proptest::num::i16::ANY,0..48),extra in "[a-z]{1,12}") {
        let schema=json!({"type":"object","required":["items"],"properties":{"items":{"type":"array","items":{"type":"integer"}}},"additionalProperties":false});
        let mut args=json!({"items":numbers});
        proptest::prop_assert!(validate_value(&schema,&args).is_ok());
        args["items"].as_array_mut().unwrap().push(json!(extra));
        proptest::prop_assert!(validate_value(&schema,&args).is_err());
        let wrong=json!({"items":[],format!("extra_{extra}"):1});
        proptest::prop_assert!(validate_value(&schema,&wrong).is_err());
    }
}

#[tokio::test]
async fn scout_curation_commits_receipts_with_pins_and_ends_at_callback_settlement() {
    let root = tempdir().unwrap();
    let root = root.path();
    let db = pool(root, "a", true).await;
    write_package(root, "alpha");
    write_package(root, "forked");
    write_package(root, "late");
    publish(&db, root, "alpha", None).await.unwrap();
    publish(&db, root, "forked", Some("alpha")).await.unwrap();
    sqlx::raw_sql("INSERT INTO agents(id,title,ephemeral_parent_id,created_at,last_activity) VALUES('review','Review','owner',0,0);
      INSERT INTO callbacks(id,sender_kind,to_agent,created_at,purpose) VALUES('run','system','review',0,'tool_scout');
      UPDATE agents SET spawn_callback_id='run' WHERE id='review';").execute(&db).await.unwrap();
    let scout = Actor::Scout {
        id: "review",
        parent: "owner",
    };
    assert!(recommend(&db, OWNER, "alpha", "review").await.is_err());
    assert!(recommend(&db, scout, "absent", "review").await.is_err());
    let suggestion = recommend(&db, scout, "alpha", "compare these photos")
        .await
        .unwrap();
    assert_eq!(suggestion.target, "owner");
    assert!(pins(&db, "a", "owner").await.unwrap().is_empty());
    assert!(change_pin(&db, "a", scout, PinAction::Attach("alpha"))
        .await
        .unwrap());
    assert!(!change_pin(&db, "a", scout, PinAction::Attach("alpha"))
        .await
        .unwrap());
    // Pin state and its intent share a WAL: failed enqueue rolls back both halves.
    sqlx::query("CREATE TRIGGER us.stop_notice BEFORE INSERT ON tool_pin_notices BEGIN SELECT RAISE(ABORT,'fixture'); END").execute(&db).await.unwrap();
    assert!(change_pin(
        &db,
        "a",
        scout,
        PinAction::Swap {
            from: "alpha",
            to: "forked"
        }
    )
    .await
    .is_err());
    assert_eq!(pins(&db, "a", "owner").await.unwrap()[0].name, "alpha");
    sqlx::query("DROP TRIGGER stop_notice")
        .execute(&db)
        .await
        .unwrap();
    assert!(change_pin(
        &db,
        "a",
        scout,
        PinAction::Swap {
            from: "alpha",
            to: "forked",
        },
    )
    .await
    .unwrap());
    let drained = drain_notices(&db, "a", 32).await.unwrap();
    assert_eq!(drained.len(), 2);
    let entries: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT rowid,message_json,origin FROM agent_history WHERE agent_id='owner' ORDER BY rowid",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(entries.len(), 3);
    for (notice, (seq, json, origin)) in std::iter::once(suggestion).chain(drained).zip(entries) {
        assert_eq!(seq, notice.row.seq);
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::to_value(notice.message).unwrap()
        );
        assert_eq!(origin, "runtime");
    }
    sqlx::query("UPDATE callbacks SET status='fulfilled' WHERE id='run'")
        .execute(&db)
        .await
        .unwrap();
    assert!(recommend(&db, scout, "alpha", "late").await.is_err());
    assert!(change_pin(&db, "a", scout, PinAction::Detach("forked"))
        .await
        .is_err());
    assert!(save(
        &db,
        scout,
        &BashConfig::default(),
        &SandboxPolicy::default(),
        &ProtectedPaths::default(),
        root,
        Path::new("late"),
        None
    )
    .await
    .is_err());
    assert!(browse(&db, "late", 1).await.unwrap().is_empty());
    assert_eq!(pins(&db, "a", "owner").await.unwrap()[0].name, "forked");
}

#[tokio::test]
async fn only_declared_output_strings_are_workspace_file_references() {
    let root = tempdir().unwrap();
    let root = root.path();
    let db = pool(root, "a", false).await;
    write_package(root, "out");
    let file = json!({"type":"string","format":"workspace-file"});
    let schema = json!({"type":"object","properties":{"pages":{"type":"array","items":{"properties":{"image": file}}},"maybe":file,"file":{"type":"string"}}});
    let path = root.join("out/tool.json");
    for (field, bad) in [
        ("input_schema", schema.clone()),
        ("output_schema", json!({"type":"string","format":"uri"})),
        (
            "output_schema",
            json!({"type":"array","format":"workspace-file"}),
        ),
    ] {
        let mut m = manifest("out");
        m[field] = bad;
        fs::write(&path, m.to_string()).unwrap();
        assert!(publish(&db, root, "out", None).await.is_err());
    }
    let mut m = manifest("out");
    m["output_schema"] = schema;
    fs::write(&path, m.to_string()).unwrap();
    publish(&db, root, "out", None).await.unwrap();
    let run = resolve(&db, "out").await.unwrap();
    let schema = &run.package.manifest.output_schema;
    let output = json!({"pages":[{"image":"one.png","note":"ignore.txt"},{"image":"two.png"}],"file":"not-a-reference.jpg"});
    validate_value(schema, &output).unwrap();
    assert_eq!(file_references(schema, &output), ["one.png", "two.png"]);
}

#[tokio::test]
async fn scoped_pin_intents_survive_restart_and_replay_without_duplicate_history() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let a = pool(root, "a", true).await;
    let b = pool(root, "b", true).await;
    write_package(root, "alpha");
    publish(&a, root, "alpha", None).await.unwrap();
    assert!(change_pin(&a, "a", OWNER, PinAction::Attach("alpha"))
        .await
        .unwrap());
    // Restart after the shared intent committed, before attempting local history.
    a.close().await;
    let a = pool(root, "a", true).await;
    assert!(drain_notices(&b, "b", 32).await.unwrap().is_empty());
    sqlx::query("CREATE TRIGGER us.stop_ack BEFORE DELETE ON tool_pin_notices BEGIN SELECT RAISE(ABORT,'fixture'); END;").execute(&a).await.unwrap();
    assert!(drain_notices(&a, "a", 32).await.is_err());
    let before: i64 = sqlx::query_scalar(
        "SELECT h.rowid FROM agent_history h
        JOIN tool_pin_notices n ON n.id=h.id WHERE n.canvas='a' AND h.agent_id='owner'",
    )
    .fetch_one(&a)
    .await
    .unwrap();
    // The local history is durable before the ACK. Recovery emits its exact seq.
    a.close().await;
    let a = pool(root, "a", true).await;
    sqlx::query("DROP TRIGGER us.stop_ack")
        .execute(&a)
        .await
        .unwrap();
    let recovered = drain_notices(&a, "a", 32).await.unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].row.seq, before);
    assert!(drain_notices(&a, "a", 32).await.unwrap().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agent_history")
            .fetch_one(&a)
            .await
            .unwrap(),
        1
    );
    assert_eq!(pins(&a, "a", "owner").await.unwrap().len(), 1);
}
