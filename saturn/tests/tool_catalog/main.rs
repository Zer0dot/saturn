//! Package publication, scoped pins and local discovery through the catalog APIs.
#![cfg(target_os = "linux")]
#[path = "../common/mod.rs"]
mod common;

use common::{exec, scalar};
use saturn::{
    config::{BashConfig, DatabaseConfig},
    db::{append_queued_notices, user_store},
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
    let owner = "INSERT OR IGNORE INTO agents(id,title,created_at,last_activity) VALUES ('owner','Owner',0,0)";
    exec(&pool, owner, &[]).await;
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
    publish_as(pool, OWNER, &ProtectedPaths::default(), root, dir, parent).await
}
async fn publish_as(
    pool: &SqlitePool,
    actor: Actor<'_>,
    protected: &ProtectedPaths,
    root: &Path,
    dir: &str,
    parent: Option<&str>,
) -> Result<ToolSummary, String> {
    let (bash, sandbox) = (BashConfig::default(), SandboxPolicy::default());
    save(
        pool,
        actor,
        &bash,
        &sandbox,
        protected,
        root,
        Path::new(dir),
        parent,
    )
    .await
}
async fn expire(pool: &SqlitePool, name: &str) {
    let idle = "UPDATE tool_packages SET idle_since=unixepoch()-14*86400 WHERE name=?";
    exec(pool, idle, &[name]).await;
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
    let old = "SELECT idle_since<=unixepoch()-14*86400 FROM tool_packages WHERE name='alpha'";
    assert!(scalar::<bool>(&a, old, &[]).await);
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
    let unprotect = "UPDATE tool_packages SET protected_until=unixepoch() WHERE name='alpha'";
    exec(&b, unprotect, &[]).await;
    assert_eq!(reclaim(&b).await.unwrap(), 1);
    assert!(publish(&b, root, "alpha", None).await.is_err());
    assert_eq!(reclaim(&a).await.unwrap(), 0);
    let seen = "SELECT COUNT(*) FROM main.tool_local_uses";
    assert_eq!(scalar::<i64>(&a, seen, &[]).await, 0);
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
    let absolute = dir.to_str().unwrap();
    assert!(publish_as(&pool, OWNER, &protected, root, absolute, None)
        .await
        .is_err());
    let declared = manifest("alpha");
    let mut bad = declared.clone();
    bad["input_schema"]["$ref"] = json!("https://invalid.example/schema");
    fs::write(dir.join("tool.json"), bad.to_string()).unwrap();
    assert!(publish(&pool, root, "alpha", None).await.is_err());
    // Neither may pass for one of the agent's own tools.
    for name in ["tool:alpha", "mcp:alpha"] {
        fs::write(dir.join("tool.json"), manifest(name).to_string()).unwrap();
        let refused = publish(&pool, root, "alpha", None).await.unwrap_err();
        assert!(refused.contains("name must match"), "{refused}");
    }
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
    recommend(&db, scout, "alpha", "compare these photos")
        .await
        .unwrap();
    assert!(pins(&db, "a", "owner").await.unwrap().is_empty());
    assert!(change_pin(&db, "a", scout, PinAction::Attach("alpha"))
        .await
        .unwrap());
    assert!(!change_pin(&db, "a", scout, PinAction::Attach("alpha"))
        .await
        .unwrap());
    // Pin state and its intent share a WAL: failed enqueue rolls back both halves.
    exec(&db, "CREATE TRIGGER us.stop_notice BEFORE INSERT ON tool_pin_notices BEGIN SELECT RAISE(ABORT,'fixture'); END", &[]).await;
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
    exec(&db, "DROP TRIGGER stop_notice", &[]).await;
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
    drain_notices(&db, "a", 32).await.unwrap();
    let stored = append_queued_notices(&db, "owner").await.unwrap();
    assert_eq!(stored.len(), 3);
    let entries: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT rowid,message_json,origin FROM agent_history WHERE agent_id='owner' ORDER BY rowid",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(entries.len(), 3);
    for ((message, row), (seq, json, origin)) in stored.into_iter().zip(entries) {
        assert_eq!(seq, row.seq);
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            serde_json::to_value(message).unwrap()
        );
        assert_eq!(origin, "runtime");
    }
    exec(
        &db,
        "UPDATE callbacks SET status='fulfilled' WHERE id='run'",
        &[],
    )
    .await;
    assert!(recommend(&db, scout, "alpha", "late").await.is_err());
    assert!(change_pin(&db, "a", scout, PinAction::Detach("forked"))
        .await
        .is_err());
    assert!(
        publish_as(&db, scout, &ProtectedPaths::default(), root, "late", None)
            .await
            .is_err()
    );
    assert!(browse(&db, "late", 1).await.unwrap().is_empty());
    assert_eq!(pins(&db, "a", "owner").await.unwrap()[0].name, "forked");
}

/// A running turn stores its own notices, so both the pin intent and the
/// receipt end up in its queue, in order.
#[tokio::test]
async fn curation_during_a_turn_leaves_its_notices_to_that_turn() {
    let root = tempdir().unwrap();
    let root = root.path();
    let db = pool(root, "a", true).await;
    write_package(root, "alpha");
    publish(&db, root, "alpha", None).await.unwrap();
    sqlx::raw_sql("INSERT INTO agents(id,title,ephemeral_parent_id,created_at,last_activity) VALUES('review','Review','owner',0,0);
      INSERT INTO callbacks(id,sender_kind,to_agent,created_at,purpose) VALUES('run','system','review',0,'tool_scout');
      UPDATE agents SET spawn_callback_id='run' WHERE id='review';
      UPDATE agents SET status='executing' WHERE id='owner';").execute(&db).await.unwrap();
    let scout = Actor::Scout {
        id: "review",
        parent: "owner",
    };
    let attached = change_pin(&db, "a", scout, PinAction::Attach("alpha")).await;
    assert!(attached.unwrap());
    drain_notices(&db, "a", 32).await.unwrap();
    recommend(&db, scout, "alpha", "fits").await.unwrap();
    for (table, rows) in [("tool_pin_notices", 0), ("agent_history", 0)] {
        let count = format!("SELECT COUNT(*) FROM {table}");
        assert_eq!(scalar::<i64>(&db, &count, &[]).await, rows, "{table}");
    }

    let stored = append_queued_notices(&db, "owner").await.unwrap();
    let texts: Vec<_> = stored
        .iter()
        .filter_map(|(message, _)| message.content.first_text())
        .collect();
    let expected = [
        "[Tool scout] Pinned `alpha`",
        "[Tool scout] Suggested `alpha` — fits",
    ];
    assert_eq!(texts, expected);
    drain_notices(&db, "a", 32).await.unwrap();
    let again = append_queued_notices(&db, "owner").await.unwrap();
    assert!(again.is_empty());
}

/// Between its two commits a drain holds no lock, so the row it queued can be
/// stored before the intent is gone. The next drain must not queue it again.
#[tokio::test]
async fn a_pin_notice_taken_before_its_ack_is_told_once() {
    let root = tempdir().unwrap();
    let root = root.path();
    let db = pool(root, "a", true).await;
    write_package(root, "alpha");
    publish(&db, root, "alpha", None).await.unwrap();
    let pinned = change_pin(&db, "a", OWNER, PinAction::Attach("alpha")).await;
    assert!(pinned.unwrap());
    // A drain that got as far as its queue commit.
    exec(&db, "CREATE TRIGGER us.stop_ack BEFORE DELETE ON tool_pin_notices BEGIN SELECT RAISE(ABORT,'fixture'); END", &[]).await;
    assert!(drain_notices(&db, "a", 32).await.is_err());
    exec(&db, "DROP TRIGGER us.stop_ack", &[]).await;

    let taken = append_queued_notices(&db, "owner").await.unwrap();
    assert_eq!(taken.len(), 1);
    drain_notices(&db, "a", 32).await.unwrap();
    let again = append_queued_notices(&db, "owner").await.unwrap();
    assert!(again.is_empty());
    let history = "SELECT COUNT(*) FROM agent_history";
    assert_eq!(scalar::<i64>(&db, history, &[]).await, 1);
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
    // Restart after the shared intent committed, before the local queue has it.
    a.close().await;
    let a = pool(root, "a", true).await;
    let queued = "SELECT COUNT(*) FROM pending_notices WHERE agent_id='owner'";
    drain_notices(&b, "b", 32).await.unwrap();
    assert_eq!(scalar::<i64>(&b, queued, &[]).await, 0);
    exec(&a, "CREATE TRIGGER us.stop_ack BEFORE DELETE ON tool_pin_notices BEGIN SELECT RAISE(ABORT,'fixture'); END", &[]).await;
    assert!(drain_notices(&a, "a", 32).await.is_err());
    // The local queue has it before the ACK. Recovery neither loses nor repeats it.
    let history = "SELECT COUNT(*) FROM agent_history";
    assert_eq!(scalar::<i64>(&a, queued, &[]).await, 1);
    assert_eq!(scalar::<i64>(&a, history, &[]).await, 0);
    a.close().await;
    let a = pool(root, "a", true).await;
    exec(&a, "DROP TRIGGER us.stop_ack", &[]).await;
    drain_notices(&a, "a", 32).await.unwrap();
    let recovered = append_queued_notices(&a, "owner").await.unwrap();
    assert_eq!(recovered.len(), 1);
    let stored = "SELECT rowid FROM agent_history WHERE agent_id='owner'";
    let (_, row) = &recovered[0];
    assert_eq!(row.seq, scalar::<i64>(&a, stored, &[]).await);
    drain_notices(&a, "a", 32).await.unwrap();
    assert_eq!(scalar::<i64>(&a, history, &[]).await, 1);
    assert_eq!(scalar::<i64>(&a, queued, &[]).await, 0);
    assert_eq!(pins(&a, "a", "owner").await.unwrap().len(), 1);
}
