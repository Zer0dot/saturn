//! Copies each write-ahead log back into its database file in the background.
//! A checkpoint syncs both files; done here, no commit waits for that.

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::MissedTickBehavior;

/// Log length, in pages (64 MiB), from which every commit checkpoints too:
/// the brake for writers that outrun the background passes.
pub(super) const BACKSTOP_PAGES: u32 = 16_384;

/// Log size worth a checkpoint. SQLite cuts a longer log back to it on starting
/// over, so a file above it has grown since.
pub(super) const LOG_BYTES: u64 = 4 << 20;

const INTERVAL: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(30);

/// Keeps the log of every database file behind `pool` short until `pool`
/// closes. Its own connections leave the pool's to the runtime.
pub async fn run_checkpointer(pool: SqlitePool) {
    let files: Vec<String> =
        match sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE file != ''")
            .fetch_all(&pool)
            .await
        {
            Ok(files) => files,
            Err(error) => {
                tracing::warn!(%error, "no background checkpoints: cannot list the database files");
                return;
            }
        };
    let options = pool.connect_options();
    let databases: Vec<(PathBuf, SqlitePool)> = files
        .into_iter()
        .map(|file| {
            let connection = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_lazy_with((*options).clone().filename(&file));
            (super::sidecar(Path::new(&file), "-wal"), connection)
        })
        .collect();
    let mut closed = pool.close_event();
    drop(pool);

    let mut ticks = tokio::time::interval(INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while closed.do_until(ticks.tick()).await.is_ok() {
        for (log, database) in &databases {
            if let Err(error) = checkpoint_grown(log, database).await {
                tracing::warn!(log = %log.display(), %error, "background checkpoint failed");
                ticks.reset_after(RETRY);
            }
        }
    }
    for (_, database) in databases {
        database.close().await;
    }
}

/// `PASSIVE` waits for no transaction and makes none wait: it copies what no
/// reader still needs in the log, and leaves the rest to the next pass.
async fn checkpoint_grown(log: &Path, database: &SqlitePool) -> Result<(), sqlx::Error> {
    match tokio::fs::metadata(log).await {
        Ok(log) if log.len() > LOG_BYTES => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
        .execute(database)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DatabaseConfig;
    use crate::db::{connect_options, sidecar, user_store};
    use sqlx::{ConnectOptions, Connection};
    use std::time::Instant;

    const DEADLINE: Duration = Duration::from_secs(60);

    /// A canvas with its user store attached; both files, canvas first.
    async fn canvas(dir: &Path) -> (SqlitePool, [PathBuf; 2]) {
        let files = ["canvas.db", "user.db"].map(|name| dir.join(name));
        let [path, store] = files.each_ref().map(|file| file.to_str().unwrap());
        let config = DatabaseConfig {
            path: path.into(),
            max_connections: 4,
            ..Default::default()
        };
        let pool = user_store::open(&config, Some(store), "default")
            .await
            .unwrap();
        for schema in ["main", "us"] {
            let create = format!("CREATE TABLE {schema}.{schema}_blobs (data)");
            sqlx::query(&create).execute(&pool).await.unwrap();
        }
        (pool, files)
    }

    async fn commit(pool: &SqlitePool, schema: &str, bytes: u64) {
        sqlx::query(&format!("INSERT INTO {schema}_blobs VALUES (zeroblob(?))"))
            .bind(bytes as i64)
            .execute(pool)
            .await
            .unwrap();
    }

    fn size(file: &Path) -> u64 {
        std::fs::metadata(file).unwrap().len()
    }

    #[tokio::test]
    async fn commits_checkpoint_only_from_the_backstop() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, [canvas, _]) = canvas(dir.path()).await;
        let before = size(&canvas);
        let half = u64::from(BACKSTOP_PAGES) / 2 * 4096;
        commit(&pool, "main", half).await;
        assert!(size(&sidecar(&canvas, "-wal")) > half);
        assert_eq!(size(&canvas), before, "a commit checkpointed");
        commit(&pool, "main", half).await;
        assert!(size(&canvas) > 2 * half, "the backstop did not");
    }

    /// A log starts over in a gap between two commits once a pass has copied it
    /// whole; the commits here must neither prevent that nor be lost to it.
    #[tokio::test(flavor = "multi_thread")]
    async fn logs_shrink_while_commits_continue_until_the_pool_closes() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, files) = canvas(dir.path()).await;
        let logs = files.each_ref().map(|file| sidecar(file, "-wal"));
        let grown = || logs.iter().filter(|log| size(log) > LOG_BYTES).count();
        let mut commits = 0;
        for schema in ["main", "us"] {
            commit(&pool, schema, 2 * LOG_BYTES).await;
        }
        for _ in 0..5 {
            commit(&pool, "main", 1).await;
            commit(&pool, "us", 1).await;
            commits += 1;
        }
        assert_eq!(grown(), 2, "commits alone never shrink a log");

        let checkpointer = tokio::spawn(run_checkpointer(pool.clone()));
        let started = Instant::now();
        while grown() > 0 {
            assert!(started.elapsed() < DEADLINE, "{} logs grown", grown());
            commit(&pool, "main", 1).await;
            commit(&pool, "us", 1).await;
            commits += 1;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        for schema in ["main", "us"] {
            let count = format!("SELECT COUNT(*) FROM {schema}_blobs WHERE length(data) = 1");
            let kept: i64 = sqlx::query_scalar(&count).fetch_one(&pool).await.unwrap();
            assert_eq!(kept, commits, "{schema}");
        }

        pool.close().await;
        tokio::time::timeout(DEADLINE, checkpointer)
            .await
            .expect("stops with the pool")
            .unwrap();
        // A closed pool can keep a connection that came back late until it drops.
        drop(pool);
        // Two connections closing at once can both leave the log. One more then
        // removes it as it closes, unless a connection is still open.
        let started = Instant::now();
        while logs.iter().any(|log| log.exists()) {
            assert!(started.elapsed() < DEADLINE, "a connection is left");
            for file in &files {
                let options = connect_options(file.to_str().unwrap(), DEADLINE);
                options.connect().await.unwrap().close().await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    #[tokio::test]
    async fn a_checkpoint_waits_for_neither_readers_nor_writers() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, [canvas, _]) = canvas(dir.path()).await;
        commit(&pool, "main", 2 * LOG_BYTES).await;
        let before = size(&canvas);
        let mut reader = pool.begin().await.unwrap();
        let count = "SELECT COUNT(*) FROM main_blobs";
        let _: i64 = sqlx::query_scalar(count)
            .fetch_one(&mut *reader)
            .await
            .unwrap();
        let mut writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let options = (*pool.connect_options()).clone();
        let own = SqlitePoolOptions::new().connect_lazy_with(options);
        let log = sidecar(&canvas, "-wal");
        // Well inside the 30 s a blocking checkpoint would wait for the writer.
        tokio::time::timeout(DEADLINE / 4, checkpoint_grown(&log, &own))
            .await
            .expect("waited for a transaction")
            .unwrap();

        assert!(size(&canvas) > before + LOG_BYTES, "nothing was copied");
        let insert = "INSERT INTO main_blobs VALUES (1)";
        sqlx::query(insert).execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
        let seen: i64 = sqlx::query_scalar(count)
            .fetch_one(&mut *reader)
            .await
            .unwrap();
        assert_eq!(seen, 1, "the reader keeps its snapshot");
    }
}
