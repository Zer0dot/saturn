use super::*;
use crate::credentials::CredentialKey;
use crate::db::{self, Skill};
use crate::provider_keys::ProviderName;
use std::cell::Cell;

thread_local! {
    /// Makes `adopt` stop between the committed copy and the rename.
    pub(crate) static CRASH_AFTER_COPY: Cell<bool> = const { Cell::new(false) };
}

fn database(dir: &std::path::Path, name: &str) -> DatabaseConfig {
    DatabaseConfig {
        path: dir.join(name).to_string_lossy().into_owned(),
        busy_timeout_secs: 5,
        ..Default::default()
    }
}

fn store(dir: &std::path::Path) -> String {
    dir.join("user.db").to_string_lossy().into_owned()
}

fn skill(name: &str) -> Skill {
    Skill {
        name: name.to_string(),
        description: "d".to_string(),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: name.to_string(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: None,
        created_at: 10,
        updated_at: 10,
        last_used_at: None,
    }
}

/// A canvas database as a pre-user-store binary left it, with one row in
/// each kind of moved table.
async fn seed_single_file_canvas(database: &DatabaseConfig, user: &str, skill_name: &str) {
    let pool = db::create_pool(database).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    db::ensure_system_user(&pool).await.unwrap();
    db::create_user(&pool, user).await.unwrap();
    let key = CredentialKey::from_secret("k");
    db::upsert_system_provider_key(&pool, &key, ProviderName::Groq, "gsk-1")
        .await
        .unwrap();
    db::save_github_pat(&pool, b"enc", "octocat", Some(1), None)
        .await
        .unwrap();
    db::upsert_skill(&pool, &skill(skill_name)).await.unwrap();
    pool.close().await;
}

async fn main_tables(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM main.sqlite_master WHERE type = 'table' ORDER BY name")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn user_names(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT display_name FROM users ORDER BY display_name")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn fresh_canvas_keeps_user_tables_only_in_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    let pool = open(&database, Some(&store(dir.path())), "default")
        .await
        .unwrap();

    let main = main_tables(&pool).await;
    let in_store: Vec<String> =
        sqlx::query_scalar("SELECT name FROM us.sqlite_master WHERE type = 'table'")
            .fetch_all(&pool)
            .await
            .unwrap();
    for table in moved_tables() {
        assert!(
            !main.iter().any(|t| t == table),
            "{table} still in canvas db"
        );
        assert!(in_store.iter().any(|t| t == table), "{table} not in store");
    }
    for canvas_table in ["agents", "credentials", "agent_skills", "integrations"] {
        assert!(main.iter().any(|t| t == canvas_table));
        assert!(!in_store.iter().any(|t| t == canvas_table));
    }
    // Unqualified SQL reaches the store.
    db::ensure_system_user(&pool).await.unwrap();
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM us.users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 1);
}

#[tokio::test]
async fn adoption_moves_existing_rows_and_reboots_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    seed_single_file_canvas(&database, "alice", "deploy").await;
    let store = store(dir.path());

    let pool = open(&database, Some(&store), "default").await.unwrap();
    assert_eq!(user_names(&pool).await, ["alice", "system"]);
    let key = CredentialKey::from_secret("k");
    let keys = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert_eq!(keys.get(ProviderName::Groq), Some("gsk-1"));
    assert!(db::get_github_pat(&pool).await.unwrap().is_some());
    let canvas: Option<String> =
        sqlx::query_scalar("SELECT created_by_canvas FROM skills WHERE name = 'deploy'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(canvas.as_deref(), Some("default"));
    // The canvas copy is kept under its legacy name, never dropped.
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.legacy_p2_users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 2);

    let dump = |pool: SqlitePool| async move {
        let users: Vec<(String, String, i64)> =
            sqlx::query_as("SELECT id, display_name, created_at FROM users ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let creds: Vec<(String, String, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT id, name, encrypted_value, created_at FROM user_credentials ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let skills: Vec<(String, i64, i64)> =
            sqlx::query_as("SELECT name, created_at, updated_at FROM skills ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap();
        let tables = main_tables(&pool).await;
        pool.close().await;
        (users, creds, skills, tables)
    };
    let first = dump(pool).await;
    for _ in 0..2 {
        let pool = open(&database, Some(&store), "default").await.unwrap();
        assert_eq!(dump(pool).await, first);
    }
}

#[tokio::test]
async fn crash_between_copy_and_rename_is_finished_by_the_next_boot() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    seed_single_file_canvas(&database, "alice", "deploy").await;
    let store = store(dir.path());

    CRASH_AFTER_COPY.with(|c| c.set(true));
    let crashed = open(&database, Some(&store), "default").await;
    CRASH_AFTER_COPY.with(|c| c.set(false));
    assert!(crashed.is_err());

    // The copy committed; the canvas tables were not touched.
    let plain = db::create_pool(&database).await.unwrap();
    assert_eq!(user_names(&plain).await, ["alice", "system"]);
    plain.close().await;

    let pool = open(&database, Some(&store), "default").await.unwrap();
    assert_eq!(user_names(&pool).await, ["alice", "system"]);
    let skills: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skills")
        .fetch_one(&pool)
        .await
        .unwrap();
    let creds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_credentials")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((skills, creds), (1, 1));
    assert!(!main_tables(&pool).await.iter().any(|t| t == "users"));
}

#[tokio::test]
async fn a_lost_store_is_rebuilt_from_the_legacy_tables() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    seed_single_file_canvas(&database, "alice", "deploy").await;
    let store = store(dir.path());
    open(&database, Some(&store), "default")
        .await
        .unwrap()
        .close()
        .await;

    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{store}{suffix}"));
    }
    let pool = open(&database, Some(&store), "default").await.unwrap();
    assert_eq!(user_names(&pool).await, ["alice", "system"]);
    assert!(db::get_github_pat(&pool).await.unwrap().is_some());
    assert!(db::get_skill(&pool, "deploy").await.unwrap().is_some());
    pool.close().await;

    // With the store intact, legacy rows are not replayed: a deleted
    // credential stays deleted.
    let pool = open(&database, Some(&store), "default").await.unwrap();
    db::clear_github_pat(&pool).await.unwrap();
    pool.close().await;
    let pool = open(&database, Some(&store), "default").await.unwrap();
    assert!(db::get_github_pat(&pool).await.unwrap().is_none());
}

#[tokio::test]
async fn a_second_canvas_keeps_the_hosts_identity_and_adds_its_skills() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let a = database(dir.path(), "a.db");
    let b = database(dir.path(), "b.db");
    seed_single_file_canvas(&a, "alice", "deploy").await;
    seed_single_file_canvas(&b, "bob", "triage").await;

    let pool_a = open(&a, Some(&store), "a").await.unwrap();
    let pool_b = open(&b, Some(&store), "b").await.unwrap();

    // Users merge by id; credentials: first canvas in wins, nothing is mixed.
    assert_eq!(user_names(&pool_b).await, ["alice", "bob", "system"]);
    let creds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_credentials")
        .fetch_one(&pool_b)
        .await
        .unwrap();
    assert_eq!(creds, 1);
    // B's own rows are still on disk in its canvas database.
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT display_name FROM main.legacy_p2_users ORDER BY 1")
            .fetch_all(&pool_b)
            .await
            .unwrap();
    assert_eq!(kept, ["bob", "system"]);

    // The catalog is the union, each row stamped with its creating canvas.
    let skills: Vec<(String, String)> =
        sqlx::query_as("SELECT name, created_by_canvas FROM skills ORDER BY name")
            .fetch_all(&pool_a)
            .await
            .unwrap();
    assert_eq!(
        skills,
        [
            ("deploy".to_string(), "a".to_string()),
            ("triage".to_string(), "b".to_string())
        ]
    );
}

#[tokio::test]
async fn boot_refuses_a_store_newer_than_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    let store = store(dir.path());
    open(&database, Some(&store), "default")
        .await
        .unwrap()
        .close()
        .await;

    let mut conn = store_options(&store, Duration::from_secs(5))
        .connect()
        .await
        .unwrap();
    sqlx::query("INSERT INTO schema_migrations (id, applied_at) VALUES (?, 0)")
        .bind(LATEST_USER_STORE_MIGRATION_ID + 1)
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();

    let refused = open(&database, Some(&store), "default").await;
    assert!(matches!(
        refused,
        Err(UserStoreError::SchemaTooNew { found, max })
            if found == LATEST_USER_STORE_MIGRATION_ID + 1 && max == LATEST_USER_STORE_MIGRATION_ID
    ));
}

#[tokio::test]
async fn boot_refuses_a_canvas_table_that_shadows_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "saturn.db");
    let store = store(dir.path());
    open(&database, Some(&store), "default")
        .await
        .unwrap()
        .close()
        .await;

    // `adopted_tables` is store bookkeeping adoption never renames.
    let plain = db::create_pool(&database).await.unwrap();
    sqlx::query("CREATE TABLE adopted_tables (x INTEGER)")
        .execute(&plain)
        .await
        .unwrap();
    plain.close().await;

    let refused = open(&database, Some(&store), "default").await;
    assert!(matches!(
        refused,
        Err(UserStoreError::Shadowed(tables)) if tables == ["adopted_tables"]
    ));
}

#[tokio::test]
async fn store_write_completes_while_another_canvas_holds_its_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let pool_a = open(&database(dir.path(), "a.db"), Some(&store), "a")
        .await
        .unwrap();
    let pool_b = open(&database(dir.path(), "b.db"), Some(&store), "b")
        .await
        .unwrap();
    db::ensure_system_user(&pool_a).await.unwrap();

    // SQLite takes the write lock on every attached database, so A's
    // canvas transaction also holds the store until it ends.
    let mut held = pool_a.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("INSERT INTO settings (key, value) VALUES ('held', '1')")
        .execute(&mut *held)
        .await
        .unwrap();

    let key = CredentialKey::from_secret("k");
    let writer = tokio::spawn({
        let (pool_b, key) = (pool_b.clone(), key.clone());
        async move {
            db::upsert_system_provider_key(&pool_b, &key, ProviderName::Groq, "gsk-b").await?;
            db::claim_skill(&pool_b, &skill("from-b"), "b").await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!writer.is_finished(), "B waits on the busy timeout");

    held.commit().await.unwrap();
    assert!(writer.await.unwrap().unwrap());
    let keys = db::get_system_provider_keys(&pool_a, &key).await.unwrap();
    assert_eq!(keys.get(ProviderName::Groq), Some("gsk-b"));
}

/// Wakes the test when a connection first waits on a lock.
type LockWait = std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>;

/// SQLite busy handler: signals the armed [`LockWait`], then keeps retrying
/// like a busy timeout of about a minute.
extern "C" fn report_lock_wait(
    wait: *mut std::ffi::c_void,
    retries: std::ffi::c_int,
) -> std::ffi::c_int {
    // SAFETY: `wait` is the leaked `LockWait` given to `sqlite3_busy_handler`.
    let wait = unsafe { &*(wait as *const LockWait) };
    if let Some(armed) = wait.lock().ok().and_then(|mut slot| slot.take()) {
        let _ = armed.send(());
    }
    std::thread::sleep(Duration::from_millis(5));
    std::ffi::c_int::from(retries < 12_000)
}

/// Replaces `conn`'s busy timeout with [`report_lock_wait`].
async fn report_lock_waits(conn: &mut SqliteConnection) -> &'static LockWait {
    let wait: &'static LockWait = Box::leak(Box::default());
    let mut handle = conn.lock_handle().await.unwrap();
    // SAFETY: live handle, locked for the call; `wait` is never freed.
    let rc = unsafe {
        libsqlite3_sys::sqlite3_busy_handler(
            handle.as_raw_handle().as_ptr(),
            Some(report_lock_wait),
            wait as *const LockWait as *mut std::ffi::c_void,
        )
    };
    assert_eq!(rc, libsqlite3_sys::SQLITE_OK);
    wait
}

/// A canvas writer holds this canvas's database and then reaches for the
/// store, as every `BEGIN IMMEDIATE` (dispatcher claims, callbacks) does. A
/// skill delete running meanwhile must not already hold the store while it
/// waits for the canvas database: that cycle stalls both for the busy
/// timeout and fails one. One runtime and one pool are enough to hit it.
#[tokio::test]
async fn skill_deletes_do_not_deadlock_with_a_canvas_writer() {
    let dir = tempfile::tempdir().unwrap();
    let mut database = database(dir.path(), "saturn.db");
    database.busy_timeout_secs = 2;
    database.max_connections = 2;
    let pool = open(&database, Some(&store(dir.path())), "default")
        .await
        .unwrap();
    // One connection is the canvas writer; every pool call below gets the
    // other, which reports when it starts waiting on a lock.
    let mut canvas_writer = pool.acquire().await.unwrap();
    let lock_wait = report_lock_waits(&mut pool.acquire().await.unwrap()).await;

    for release in [false, true] {
        let name = if release { "released" } else { "deleted" };
        assert!(db::claim_skill(&pool, &skill(name), "default")
            .await
            .unwrap());

        let mut held = canvas_writer.begin().await.unwrap();
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES ('held', ?)")
            .bind(name)
            .execute(&mut *held)
            .await
            .unwrap();

        let (armed, waiting) = tokio::sync::oneshot::channel();
        *lock_wait.lock().unwrap() = Some(armed);
        let deleter = tokio::spawn({
            let pool = pool.clone();
            async move {
                if release {
                    db::release_skill_claim(&pool, &skill(name), "default").await
                } else {
                    db::delete_skill(&pool, name).await
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(60), waiting)
            .await
            .unwrap_or_else(|_| panic!("{name}: never waited for the canvas writer"))
            .unwrap();

        // Fails after the 2 s busy timeout if the waiting delete holds the
        // store; its own wait outlasts that.
        let reached = sqlx::query("DELETE FROM us.skills WHERE name = 'absent'")
            .execute(&mut *held)
            .await;
        assert!(
            reached.is_ok(),
            "{name}: the store was locked by the waiting delete: {reached:?}"
        );
        held.commit().await.unwrap();

        deleter.await.unwrap().unwrap();
        assert!(db::get_skill(&pool, name).await.unwrap().is_none());
    }
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn sessions_and_skill_names_are_shared_between_canvases() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let pool_a = open(&database(dir.path(), "a.db"), Some(&store), "a")
        .await
        .unwrap();
    let pool_b = open(&database(dir.path(), "b.db"), Some(&store), "b")
        .await
        .unwrap();

    // A session first seen (and later revoked) on A is the same row on B.
    use db::SessionCheck;
    assert_eq!(
        db::check_session(&pool_a, "nonce-1", "alice")
            .await
            .unwrap(),
        SessionCheck::Valid
    );
    assert_eq!(
        db::check_session(&pool_b, "nonce-1", "mallory")
            .await
            .unwrap(),
        SessionCheck::IdentityMismatch
    );
    db::revoke_session(&pool_a, "nonce-1").await.unwrap();
    assert_eq!(
        db::check_session(&pool_b, "nonce-1", "alice")
            .await
            .unwrap(),
        SessionCheck::Revoked
    );

    // One catalog: the second claim of a name loses, whichever canvas asks.
    assert!(db::claim_skill(&pool_a, &skill("deploy"), "a")
        .await
        .unwrap());
    assert!(!db::claim_skill(&pool_b, &skill("deploy"), "b")
        .await
        .unwrap());
    // B cannot release A's claim.
    db::release_skill_claim(&pool_b, &skill("deploy"), "b")
        .await
        .unwrap();
    assert!(db::get_skill(&pool_b, "deploy").await.unwrap().is_some());
}

#[tokio::test]
async fn attachment_to_a_skill_missing_from_the_catalog_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agents (id, title, status, last_activity, created_at) \
         VALUES ('a1', 't', 'idle', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    db::upsert_skill(&pool, &skill("kept")).await.unwrap();
    for name in ["kept", "gone"] {
        sqlx::query(
            "INSERT INTO agent_skills (agent_id, skill_name, attached_at, attached_by) \
             VALUES ('a1', ?, 0, 'user')",
        )
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }
    let attached = db::list_attached_skills(&pool, "a1").await.unwrap();
    assert_eq!(attached.len(), 1);
}

#[tokio::test]
async fn generation_moves_on_credential_writes_from_any_canvas() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let pool_a = open(&database(dir.path(), "a.db"), Some(&store), "a")
        .await
        .unwrap();
    let pool_b = open(&database(dir.path(), "b.db"), Some(&store), "b")
        .await
        .unwrap();
    db::ensure_system_user(&pool_a).await.unwrap();

    let before = generation(&pool_b).await.unwrap();
    let key = CredentialKey::from_secret("k");
    db::upsert_system_provider_key(&pool_a, &key, ProviderName::Groq, "gsk")
        .await
        .unwrap();
    let after_key = generation(&pool_b).await.unwrap();
    assert!(after_key > before);
    db::save_github_pat(&pool_a, b"enc", "octocat", None, None)
        .await
        .unwrap();
    assert!(generation(&pool_b).await.unwrap() > after_key);
    // Login and catalog writes are read from the database on use; no reload.
    let settled = generation(&pool_b).await.unwrap();
    #[cfg(feature = "hosted")]
    db::check_session(&pool_a, "n", "alice").await.unwrap();
    db::upsert_skill(&pool_a, &skill("s")).await.unwrap();
    assert_eq!(generation(&pool_b).await.unwrap(), settled);
}

#[tokio::test]
async fn users_are_merged_by_id_into_a_store_that_already_booted() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    // The destination host has booted: its store already holds `system`.
    let host = open(&database(dir.path(), "host.db"), Some(&store), "host")
        .await
        .unwrap();
    db::ensure_system_user(&host).await.unwrap();
    let carol = db::create_user(&host, "carol").await.unwrap();

    let b = database(dir.path(), "b.db");
    seed_single_file_canvas(&b, "bob", "triage").await;
    let seeded = db::create_pool(&b).await.unwrap();
    let bob: String = sqlx::query_scalar("SELECT id FROM users WHERE display_name = 'bob'")
        .fetch_one(&seeded)
        .await
        .unwrap();
    // An id the host already has keeps the host's row.
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, 'not-carol', 1)")
        .bind(&carol.id)
        .execute(&seeded)
        .await
        .unwrap();
    seeded.close().await;

    let pool_b = open(&b, Some(&store), "b").await.unwrap();
    assert_eq!(user_names(&pool_b).await, ["bob", "carol", "system"]);
    let adopted: String = sqlx::query_scalar("SELECT id FROM users WHERE display_name = 'bob'")
        .fetch_one(&host)
        .await
        .unwrap();
    assert_eq!(
        adopted, bob,
        "canvas rows keep pointing at the same user id"
    );
}

#[tokio::test]
async fn adopted_sessions_keep_their_revocations() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let host = open(&database(dir.path(), "host.db"), Some(&store), "host")
        .await
        .unwrap();
    // The host saw `shared` and still believes it live.
    sqlx::query(
        "INSERT INTO sessions (nonce, identity, issued_at, last_seen_at, revoked_at) \
         VALUES ('shared', 'alice', 50, 60, NULL), ('host-revoked', 'alice', 5, 6, 7)",
    )
    .execute(&host)
    .await
    .unwrap();

    let b = database(dir.path(), "b.db");
    seed_single_file_canvas(&b, "bob", "triage").await;
    let seeded = db::create_pool(&b).await.unwrap();
    sqlx::query(
        "INSERT INTO sessions (nonce, identity, issued_at, last_seen_at, revoked_at) \
         VALUES ('shared', 'alice', 10, 20, 30), ('gone', 'bob', 1, 2, 3), \
                ('host-revoked', 'alice', 5, 6, NULL), ('live', 'bob', 1, 2, NULL)",
    )
    .execute(&seeded)
    .await
    .unwrap();
    seeded.close().await;

    let pool_b = open(&b, Some(&store), "b").await.unwrap();
    let rows: Vec<(String, i64, Option<i64>)> =
        sqlx::query_as("SELECT nonce, issued_at, revoked_at FROM sessions ORDER BY nonce")
            .fetch_all(&pool_b)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            ("gone".to_string(), 1, Some(3)),
            ("host-revoked".to_string(), 5, Some(7)),
            ("live".to_string(), 1, None),
            ("shared".to_string(), 10, Some(30)),
        ]
    );
    #[cfg(feature = "hosted")]
    for nonce in ["gone", "shared", "host-revoked"] {
        assert!(
            !matches!(
                db::check_session(&host, nonce, "alice").await.unwrap(),
                db::SessionCheck::Valid
            ),
            "{nonce} must not revive"
        );
    }
}

#[tokio::test]
async fn refresh_lease_is_exclusive_across_canvases() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let pool_a = open(&database(dir.path(), "a.db"), Some(&store), "a")
        .await
        .unwrap();
    let pool_b = open(&database(dir.path(), "b.db"), Some(&store), "b")
        .await
        .unwrap();

    let held = acquire_refresh_lease(&pool_a, "test-owner").await.unwrap();
    assert!(held.is_some());
    assert!(acquire_refresh_lease(&pool_b, "test-owner")
        .await
        .unwrap()
        .is_none());
    // A different credential is not blocked.
    let other = acquire_refresh_lease(&pool_b, "codex").await.unwrap();
    other.unwrap().release().await;

    held.unwrap().release().await;
    let next = acquire_refresh_lease(&pool_b, "test-owner").await.unwrap();
    assert!(next.is_some());

    // A holder that died without releasing only blocks until expiry.
    sqlx::query("UPDATE us.refresh_leases SET expires_at = 0 WHERE name = 'test-owner'")
        .execute(&pool_a)
        .await
        .unwrap();
    let taken_over = acquire_refresh_lease(&pool_a, "test-owner").await.unwrap();
    assert!(taken_over.is_some());
    // The stale holder's late release must not free the new holder's lease.
    next.unwrap().release().await;
    assert!(acquire_refresh_lease(&pool_b, "test-owner")
        .await
        .unwrap()
        .is_none());

    // Without a user store there is nothing to coordinate with.
    let solo = open(&database(dir.path(), "solo.db"), None, "solo")
        .await
        .unwrap();
    assert!(acquire_refresh_lease(&solo, "test-owner")
        .await
        .unwrap()
        .is_some());
    assert!(acquire_refresh_lease(&solo, "test-owner")
        .await
        .unwrap()
        .is_some());
}

/// Every canvas column that can hold a user id, as `(id, where)` rows.
const USER_REFS: &str = "\
    SELECT owner_user_id AS id, 'credentials' AS place FROM credentials \
    UNION ALL SELECT created_by_id, 'integrations' FROM integrations \
        WHERE created_by_kind = 'user' \
    UNION ALL SELECT target_user_id, 'callbacks.target' FROM callbacks \
        WHERE target_user_id IS NOT NULL \
    UNION ALL SELECT sender_id, 'callbacks.sender' FROM callbacks WHERE sender_kind = 'user' \
    UNION ALL SELECT sender_id, 'messages' FROM messages WHERE sender_kind = 'user'";

#[tokio::test]
async fn a_different_user_with_a_taken_name_is_adopted_under_a_suffixed_name() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let host = open(&database(dir.path(), "host.db"), Some(&store), "host")
        .await
        .unwrap();
    db::ensure_system_user(&host).await.unwrap();
    let host_alice = db::create_user(&host, "alice").await.unwrap();
    let shared = db::create_user(&host, "carol").await.unwrap();
    // The first suffix is taken too.
    db::create_user(&host, "Alice-2").await.unwrap();
    // A name already at the length limit, in multi-byte characters.
    let long = "é".repeat(crate::api::auth::MAX_DISPLAY_NAME_LEN);
    db::create_user(&host, &long).await.unwrap();

    // The imported canvas: a different alice who owns rows of every kind.
    let b = database(dir.path(), "b.db");
    seed_single_file_canvas(&b, "alice", "triage").await;
    let seeded = db::create_pool(&b).await.unwrap();
    let alice: String = sqlx::query_scalar("SELECT id FROM users WHERE display_name = 'alice'")
        .fetch_one(&seeded)
        .await
        .unwrap();
    assert_ne!(alice, host_alice.id);
    // The same identity under another name still merges into the host's row.
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES (?, 'caroline', 1)")
        .bind(&shared.id)
        .execute(&seeded)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO agents (id, title, status, last_activity, created_at) \
         VALUES ('agent-1', 'worker', 'idle', 1, 1)",
    )
    .execute(&seeded)
    .await
    .unwrap();
    // An agent of the canvas already uses the next suffix as its title.
    sqlx::query(
        "INSERT INTO agents (id, title, status, last_activity, created_at) \
         VALUES ('agent-2', 'ALICE-3', 'idle', 1, 1)",
    )
    .execute(&seeded)
    .await
    .unwrap();
    sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ('long-user', ?, 1)")
        .bind(&long)
        .execute(&seeded)
        .await
        .unwrap();
    for owner in [&alice, &shared.id] {
        db::create_credential(&seeded, owner, "token", vec![1])
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO integrations (id, node_type, title, created_by_kind, created_by_id, \
                 created_at, updated_at) VALUES (?, 'http', 't', 'user', ?, 1, 1)",
        )
        .bind(format!("int-{owner}"))
        .bind(owner)
        .execute(&seeded)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO callbacks (id, sender_kind, sender_id, to_agent, created_at, \
                 target_user_id) VALUES (?, 'user', ?, 'agent-1', 1, ?)",
        )
        .bind(format!("cb-{owner}"))
        .bind(owner)
        .bind(owner)
        .execute(&seeded)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, to_agent, msg_type, payload, created_at, sender_kind, \
                 sender_id) VALUES (?, 'agent-1', 'standard', 'hi', 1, 'user', ?)",
        )
        .bind(format!("msg-{owner}"))
        .bind(owner)
        .execute(&seeded)
        .await
        .unwrap();
    }
    seeded.close().await;

    let pool_b = open(&b, Some(&store), "b").await.unwrap();

    let shortened = format!(
        "{}-2",
        "é".repeat(crate::api::auth::MAX_DISPLAY_NAME_LEN - 2)
    );
    assert_eq!(
        shortened.chars().count(),
        crate::api::auth::MAX_DISPLAY_NAME_LEN
    );
    let expected = [
        "Alice-2",
        "alice",
        "alice-4",
        "carol",
        "system",
        shortened.as_str(),
        long.as_str(),
    ];
    assert_eq!(
        user_names(&pool_b).await,
        [
            "Alice-2",
            "alice",
            "alice-4",
            "carol",
            "system",
            shortened.as_str(),
            long.as_str()
        ]
    );
    let name_of = |id: String| {
        let pool = pool_b.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT display_name FROM users WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(name_of(host_alice.id.clone()).await, "alice");
    assert_eq!(name_of(alice.clone()).await, "alice-4");
    assert_eq!(name_of("long-user".to_string()).await, shortened);
    assert_eq!(name_of(shared.id.clone()).await, "carol");

    let refs: Vec<(String, String)> = sqlx::query_as(USER_REFS).fetch_all(&pool_b).await.unwrap();
    assert_eq!(refs.len(), 10);
    let dangling: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT id, place FROM ({USER_REFS}) WHERE id NOT IN (SELECT id FROM users)"
    ))
    .fetch_all(&pool_b)
    .await
    .unwrap();
    assert_eq!(dangling, []);
    assert!(refs.iter().all(|(id, _)| *id != host_alice.id));
    assert_eq!(refs.iter().filter(|(id, _)| *id == alice).count(), 5);

    // A reboot adopts nothing twice.
    pool_b.close().await;
    let pool_b = open(&b, Some(&store), "b").await.unwrap();
    assert_eq!(user_names(&pool_b).await, expected);
}

#[tokio::test]
async fn a_fresh_store_has_the_canvas_registry_and_the_default_canvas() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();
    for table in [
        "canvases",
        "canvas_members",
        "canvas_invites",
        "key_verifier",
    ] {
        let found: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM us.sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(found, 1, "{table}");
    }
    let rows: Vec<(String, i64, String)> =
        sqlx::query_as("SELECT id, ordinal, access FROM us.canvases")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows, [("default".to_string(), 0, "open".to_string())]);
    pool.close().await;

    // The registry lives only in the store, so a second boot (which runs
    // the shadow guard again) finds nothing to refuse or to redo.
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();
    let canvases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM us.canvases")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(canvases, 1);
}

#[tokio::test]
async fn canvas_lifecycle_upgrades_preserve_previous_registry_rows() {
    for previous in [2_i64, 3, 4, 5] {
        let dir = tempfile::tempdir().unwrap();
        let db = store(dir.path());
        let mut conn = store_options(&db, Duration::from_secs(5))
            .connect()
            .await
            .unwrap();
        let mut seed = conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)",
        )
        .execute(&mut *seed)
        .await
        .unwrap();
        for (id, schema) in [
            (1, MIGRATION_1),
            (2, MIGRATION_2),
            (3, MIGRATION_3),
            (4, MIGRATION_4),
            (5, MIGRATION_5),
        ] {
            if id > previous {
                break;
            }
            sqlx::raw_sql(schema).execute(&mut *seed).await.unwrap();
            sqlx::query("INSERT INTO schema_migrations VALUES (?,0)")
                .bind(id)
                .execute(&mut *seed)
                .await
                .unwrap();
        }
        sqlx::raw_sql("INSERT INTO canvases VALUES ('live','Existing team',2,'members','alice',42);
                       INSERT INTO canvas_members VALUES ('live','alice','owner',NULL,42);
                       INSERT INTO canvas_invites VALUES ('test-hash','live','alice',42,420,NULL,NULL,NULL);")
            .execute(&mut *seed).await.unwrap();
        sqlx::raw_sql("INSERT INTO claude_auth (id, encrypted_refresh, expires_at, updated_at) VALUES (1, x'01', 1, 1);
                       INSERT INTO codex_auth (id, encrypted_refresh, expires_at, updated_at) VALUES (1, x'02', 1, 1);
                       INSERT INTO custom_providers VALUES ('a','Claude','https://api.anthropic.com','anthropic',x'01',1,'claude'),
                                                           ('b','Claude','https://api.anthropic.com','anthropic',x'02',2,NULL);
                       INSERT INTO custom_models VALUES ('m','a','model-a','A',NULL,1), ('n','b','model-b','B',NULL,1);
                       INSERT INTO refresh_leases VALUES ('claude','a',99), ('codex','b',99);")
            .execute(&mut *seed).await.unwrap();
        let archived = "INSERT INTO retired_canvases VALUES ('retired',1,41,'alice',NULL)";
        if previous >= 3 {
            sqlx::query(archived).execute(&mut *seed).await.unwrap();
        }
        seed.commit().await.unwrap();

        // An interrupted upgrade must publish neither tables nor its version.
        let mut pending = conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
        if previous == 2 {
            sqlx::raw_sql(MIGRATION_3)
                .execute(&mut *pending)
                .await
                .unwrap();
        }
        if previous < 4 {
            sqlx::raw_sql(MIGRATION_4)
                .execute(&mut *pending)
                .await
                .unwrap();
        }
        if previous < 5 {
            sqlx::raw_sql(MIGRATION_5)
                .execute(&mut *pending)
                .await
                .unwrap();
        }
        sqlx::raw_sql(MIGRATION_6)
            .execute(&mut *pending)
            .await
            .unwrap();
        pending.rollback().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM claude_auth")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            1
        );
        conn.close().await.unwrap();

        for _ in 0..2 {
            migrate_store(&db, Duration::from_secs(5)).await.unwrap();
        }
        let mut conn = store_options(&db, Duration::from_secs(5))
            .connect()
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT MAX(id) FROM schema_migrations")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            LATEST_USER_STORE_MIGRATION_ID
        );
        let remaining: Vec<String> = sqlx::query_scalar("SELECT model_id FROM custom_models")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert_eq!(remaining, ["model-b"]);
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='claude_auth')
            AND EXISTS(SELECT 1 FROM retired_model_names WHERE name='anthropic::model-a')
            AND NOT EXISTS(SELECT 1 FROM custom_providers WHERE managed_by='claude')
            AND EXISTS(SELECT 1 FROM custom_providers WHERE id='b' AND encrypted_key=x'02')
            AND EXISTS(SELECT 1 FROM codex_auth WHERE encrypted_refresh=x'02')
            AND NOT EXISTS(SELECT 1 FROM refresh_leases WHERE name='claude')
            AND EXISTS(SELECT 1 FROM refresh_leases WHERE name='codex')"
        )
        .fetch_one(&mut conn)
        .await
        .unwrap());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM canvases WHERE (id='default' AND access='open') OR (id='live' AND name='Existing team' AND ordinal=2 AND created_at=42)")
            .fetch_one(&mut conn).await.unwrap(), 2);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM canvas_members WHERE canvas_id='live' AND user_id='alice' AND role='owner'")
            .fetch_one(&mut conn).await.unwrap(), 1);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM canvas_invites WHERE token_hash='test-hash' AND canvas_id='live'")
            .fetch_one(&mut conn).await.unwrap(), 1);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM retired_canvases WHERE id='retired' AND ordinal=1 AND quarantined_at IS NULL")
            .fetch_one(&mut conn).await.unwrap(), i64::from(previous >= 3));
        let pending_scan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT id FROM retired_canvases
             WHERE quarantined_at IS NULL AND id > ? ORDER BY id LIMIT ?",
        )
        .bind("")
        .bind(16)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(pending_scan
            .iter()
            .any(|row| row.3.contains("retired_canvas_pending")));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM canvas_import_receipts")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            0
        );
    }
}

async fn verifier_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM us.key_verifier")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_shared_store_refuses_a_runtime_with_other_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();
    let keys = KeyTags::new("credentials-key", "session-secret");

    // A store nobody asked to share is neither recorded nor checked.
    verify_keys(&pool, &keys, false).await.unwrap();
    assert_eq!(verifier_rows(&pool).await, 0);
    verify_keys(&pool, &KeyTags::new("other", "other"), false)
        .await
        .unwrap();

    // The first runtime given the store explicitly records its secrets.
    verify_keys(&pool, &keys, true).await.unwrap();
    assert_eq!(verifier_rows(&pool).await, 1);
    let stored: String = sqlx::query_scalar("SELECT credentials_tag FROM us.key_verifier")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!stored.contains("credentials-key"));

    // From then on every runtime is checked, however it found the store.
    for record in [true, false] {
        verify_keys(&pool, &keys, record).await.unwrap();
        for other in [
            KeyTags::new("another-credentials-key", "session-secret"),
            KeyTags::new("credentials-key", "another-session-secret"),
        ] {
            assert!(matches!(
                verify_keys(&pool, &other, record).await,
                Err(UserStoreError::KeyMismatch)
            ));
        }
    }
    assert_eq!(verifier_rows(&pool).await, 1);
}

#[tokio::test]
async fn creating_a_canvas_registers_it_with_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();

    let first = db::create_canvas(&pool, "Research", "ada").await.unwrap();
    let second = db::create_canvas(&pool, "Research", "ada").await.unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(first.path(), format!("/c/{}", first.id));
    assert_eq!(first.id.len(), 13);
    assert!(first.id.starts_with('c'));
    assert!(first
        .id
        .chars()
        .all(|c| c.is_ascii_lowercase() || ('2'..='7').contains(&c)));

    let rows: Vec<(String, i64, String, String, String)> = sqlx::query_as(
        "SELECT c.id, c.ordinal, c.access, m.user_id, m.role FROM us.canvases c \
         JOIN us.canvas_members m ON m.canvas_id = c.id ORDER BY c.ordinal",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let row = |c: &db::Canvas, ordinal| {
        (
            c.id.clone(),
            ordinal,
            "members".to_string(),
            "ada".to_string(),
            "owner".to_string(),
        )
    };
    assert_eq!(rows, [row(&first, 1), row(&second, 2)]);

    // Ada sees the open default canvas and her own; Bob only the default.
    let seen = |canvases: Vec<db::Canvas>| {
        canvases
            .into_iter()
            .map(|c| (c.id, c.role))
            .collect::<Vec<_>>()
    };
    let owner = Some("owner".to_string());
    assert_eq!(
        seen(db::list_canvases_for(&pool, "ada").await.unwrap()),
        [
            ("default".to_string(), None),
            (first.id.clone(), owner.clone()),
            (second.id.clone(), owner),
        ]
    );
    assert_eq!(
        seen(db::list_canvases_for(&pool, "bob").await.unwrap()),
        [("default".to_string(), None)]
    );
    assert!(db::may_use_canvas(&pool, &first.id, "ada").await.unwrap());
    assert!(!db::may_use_canvas(&pool, &first.id, "bob").await.unwrap());
    // A canvas the registry has never heard of behaves as before it existed.
    assert!(db::may_use_canvas(&pool, "unregistered", "bob")
        .await
        .unwrap());

    // Anyone who may enter some canvas may create one: Bob through the
    // open default canvas, and no longer once nothing admits him.
    assert!(db::may_create_canvas(&pool, "bob").await.unwrap());
    sqlx::query("UPDATE us.canvases SET access = 'members' WHERE id = 'default'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!db::may_create_canvas(&pool, "bob").await.unwrap());
    assert!(db::may_create_canvas(&pool, "ada").await.unwrap());
}

#[tokio::test]
async fn a_host_holds_at_most_the_canvas_limit() {
    let dir = tempfile::tempdir().unwrap();
    let pool = open(
        &database(dir.path(), "saturn.db"),
        Some(&store(dir.path())),
        "default",
    )
    .await
    .unwrap();
    for n in 1..db::MAX_CANVASES {
        db::create_canvas(&pool, &format!("canvas {n}"), "ada")
            .await
            .unwrap();
    }
    assert!(matches!(
        db::create_canvas(&pool, "one too many", "ada").await,
        Err(db::CreateCanvasError::Limit)
    ));
    let (canvases, members): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM us.canvases), (SELECT COUNT(*) FROM us.canvas_members)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (canvases, members),
        (db::MAX_CANVASES, db::MAX_CANVASES - 1)
    );
}

/// Every row of every store table, as text.
async fn store_contents(pool: &SqlitePool) -> Vec<String> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM us.sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for table in tables {
        let columns: Vec<String> =
            sqlx::query_scalar(&format!("SELECT name FROM us.pragma_table_info('{table}')"))
                .fetch_all(pool)
                .await
                .unwrap();
        let cells = columns
            .iter()
            .map(|c| format!("quote(\"{c}\")"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT {cells} FROM us.\"{table}\" ORDER BY 1"))
                .fetch_all(pool)
                .await
                .unwrap();
        out.push(format!("{table}: {rows:?}"));
    }
    out
}

#[tokio::test]
async fn a_canvas_with_other_secrets_is_refused_before_anything_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let keys = KeyTags::new("credentials-key", "session-secret");
    let host = open_with_keys(
        &database(dir.path(), "host.db"),
        Some(&store),
        "default",
        Some((&keys, true)),
    )
    .await
    .unwrap();
    let before = store_contents(&host).await;
    assert!(before.iter().any(|t| t.starts_with("key_verifier: [\"")));

    // A canvas with its own users, credentials and skills, booted against
    // the host's store with different secrets.
    let canvas = database(dir.path(), "canvas.db");
    seed_single_file_canvas(&canvas, "mallory", "canvas-skill").await;
    for record in [true, false] {
        let refused = open_with_keys(
            &canvas,
            Some(&store),
            "other",
            Some((&KeyTags::new("another-key", "session-secret"), record)),
        )
        .await;
        assert!(matches!(refused, Err(UserStoreError::KeyMismatch)));
    }
    assert_eq!(store_contents(&host).await, before);

    // Nothing was retired on the canvas side either, so the right secrets
    // still adopt it.
    let pool = open_with_keys(&canvas, Some(&store), "other", Some((&keys, false)))
        .await
        .unwrap();
    assert!(user_names(&pool).await.contains(&"mallory".to_string()));
}

#[tokio::test]
async fn inactive_login_copy_only_blocks_names_during_store_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let database = database(dir.path(), "fixture.sqlite");
    let store = store(dir.path());
    let pool = db::create_pool(&database).await.unwrap();
    db::run_migrations_through(&pool, 46).await.unwrap();
    sqlx::raw_sql("INSERT INTO custom_providers VALUES ('a','Claude','https://api.anthropic.com','anthropic',x'01',1,'claude');
        INSERT INTO custom_models VALUES ('m','a','old','Old',NULL,1);
        INSERT INTO settings VALUES ('claude_login_model_limits','{\"catalog\":[\"claude-offline\"]}'),('tier_normal','anthropic::claude-offline');
        ALTER TABLE custom_providers RENAME TO legacy_p2_custom_providers;
        ALTER TABLE custom_models RENAME TO legacy_p2_custom_models;
        ALTER TABLE claude_auth RENAME TO legacy_p2_claude_auth;")
        .execute(&pool).await.unwrap();
    pool.close().await;
    let timeout = Duration::from_secs(5);
    migrate_store(&store, timeout).await.unwrap();
    let mut conn = store_options(&store, timeout).connect().await.unwrap();
    sqlx::query("INSERT INTO adopted_tables VALUES ('default','custom_providers',1), ('default','custom_models',1)")
        .execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
    let pool = open(&database, Some(&store), "default").await.unwrap();
    assert_eq!(
        db::all_custom_model_names(&pool).await.unwrap(),
        ["anthropic::claude-offline"]
    );
    assert!(
        db::list_custom_model_overrides(&pool, &CredentialKey::from_secret("fixture"), false)
            .await
            .unwrap()[0]
            .1
            .retired
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS(SELECT 1 FROM main.legacy_p2_custom_providers)
        AND NOT EXISTS(SELECT 1 FROM main.legacy_p2_custom_models)
        AND NOT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name='legacy_p2_claude_auth')"
    )
    .fetch_one(&pool)
    .await
    .unwrap());
    pool.close().await;
    let replacement = dir.path().join("replacement.sqlite");
    let pool = open(&database, replacement.to_str(), "default")
        .await
        .unwrap();
    let mut names = db::all_custom_model_names(&pool).await.unwrap();
    names.sort();
    assert_eq!(names, ["anthropic::claude-offline", "anthropic::old"]);
    assert!(db::list_custom_providers_with_key_status(&pool)
        .await
        .unwrap()
        .is_empty());
}
