use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, Error, ErrorCode, OpenFlags, TransactionBehavior};

pub const DEFAULT_ID: &str = "default";
pub(crate) const RETIREMENT_BATCH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub ordinal: u32,
}

#[derive(Default)]
pub(crate) struct Snapshot {
    pub active: Vec<Entry>,
    pub pending: Vec<String>,
}

impl Snapshot {
    pub(crate) fn is_active(&self, id: &str, ordinal: u32) -> bool {
        // The registry orders by unique port slot; a moved canvas must restart.
        self.active
            .binary_search_by_key(&ordinal, |entry| entry.ordinal)
            .is_ok_and(|index| self.active[index].id == id)
    }
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn open(store: &Path, mode: OpenFlags) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(store, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_millis(250))?;
    Ok(conn)
}

fn missing_table(error: &Error, table: &str) -> bool {
    matches!(error, Error::SqliteFailure(code, Some(message))
        if code.code == ErrorCode::Unknown && message == &format!("no such table: {table}"))
}

/// A single indexed read on the authoritative store. Only the pre-migration
/// schema can be treated as having no tombstones; an unreadable store must not
/// admit traffic based on the supervisor's last process poll.
pub(crate) fn retired(store: &Path, id: &str) -> rusqlite::Result<bool> {
    let conn = open(store, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    tombstone(&conn, id)
}

fn tombstone(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    match conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM retired_canvases WHERE id = ?1)",
        [id],
        |row| row.get(0),
    ) {
        Err(error) if missing_table(&error, "retired_canvases") => Ok(false),
        result => result,
    }
}

/// Serialize the small spawn operation with the retirement intent. A stale
/// process snapshot, backoff timer or completed health check cannot spawn a
/// service after deletion commits.
pub fn launch<T>(
    store: &Path,
    id: &str,
    spawn: impl FnOnce() -> std::io::Result<T>,
) -> Result<Option<T>, String> {
    let launch = || -> rusqlite::Result<_> {
        let mut conn = open(store, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tombstone(&tx, id)?
            || !tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM canvases WHERE id = ?1)",
                [id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(Ok(None));
        }
        // Roll back the otherwise empty write transaction when `tx` drops.
        Ok(spawn().map(Some))
    };
    launch()
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Read active and retired rows from the same snapshot. Otherwise a retirement
/// committed between the two reads could both start and retire one canvas.
pub(crate) fn snapshot(store: &Path, after: &str) -> Result<Snapshot, String> {
    match store.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Snapshot::default());
        }
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    load(store, after).map_err(|error| error.to_string())
}

fn load(store: &Path, after: &str) -> rusqlite::Result<Snapshot> {
    let mut conn = open(store, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction()?;
    let active = active(&tx)?;
    let mut statement = match tx.prepare(
        "SELECT id FROM retired_canvases WHERE quarantined_at IS NULL AND id > ?1
         ORDER BY id LIMIT ?2",
    ) {
        Ok(statement) => statement,
        Err(error) if missing_table(&error, "retired_canvases") => {
            return Ok(Snapshot {
                active,
                pending: Vec::new(),
            });
        }
        Err(error) => return Err(error),
    };
    let pending = statement
        .query_map((after, RETIREMENT_BATCH as u32), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Snapshot { active, pending })
}

pub fn registered(store: &Path) -> Result<Vec<Entry>, String> {
    snapshot(store, "").map(|snapshot| snapshot.active)
}

fn active(conn: &Connection) -> rusqlite::Result<Vec<Entry>> {
    let mut statement = match conn
        .prepare("SELECT id, ordinal FROM canvases WHERE id != 'default' ORDER BY ordinal")
    {
        Ok(statement) => statement,
        Err(error) if missing_table(&error, "canvases") => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, ordinal) = row?;
        match u32::try_from(ordinal) {
            Ok(ordinal) if ordinal > 0 && valid_id(&id) && id != DEFAULT_ID => {
                entries.push(Entry { id, ordinal });
            }
            _ => tracing::warn!(id, ordinal, "ignoring unusable canvas registry row"),
        }
    }
    Ok(entries)
}

pub(crate) fn mark_quarantined(store: &Path, id: &str) -> rusqlite::Result<()> {
    let conn = open(store, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute(
        "UPDATE retired_canvases SET quarantined_at = unixepoch()
         WHERE id = ?1 AND quarantined_at IS NULL",
        [id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_canvas_requires_the_same_id_and_port_slot() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL UNIQUE);
             INSERT INTO canvases VALUES ('last', 90), ('first', 1), ('middle', 16), ('default', 0);",
        )
        .unwrap();
        let snapshot = Snapshot {
            active: active(&conn).unwrap(),
            ..Snapshot::default()
        };
        for id in ["first", "middle", "last", "default", "removed"] {
            for ordinal in [0, 1, 2, 16, 90, u32::MAX] {
                let expected =
                    matches!((id, ordinal), ("first", 1) | ("middle", 16) | ("last", 90));
                assert_eq!(
                    snapshot.is_active(id, ordinal),
                    expected,
                    "{id} at {ordinal}"
                );
            }
        }
    }

    #[test]
    fn missing_store_and_missing_table_are_empty() {
        let dir = std::env::temp_dir().join(format!("supervisor-registry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("user.db");
        let _ = std::fs::remove_file(&store);
        assert!(snapshot(&store, "").unwrap().active.is_empty());
        assert!(retired(&store, "zero2").is_err());
        let conn = Connection::open(&store).unwrap();
        conn.execute_batch("CREATE TABLE users (id TEXT)").unwrap();
        assert!(snapshot(&store, "").unwrap().active.is_empty());
        assert!(!retired(&store, "zero2").unwrap());
        conn.execute_batch(
            "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL UNIQUE);
             INSERT INTO canvases VALUES ('default', 0), ('cabc', 2), ('bad/id', 3), ('neg', -1), ('zero2', 1);",
        )
        .unwrap();
        let ids: Vec<_> = snapshot(&store, "")
            .unwrap()
            .active
            .into_iter()
            .map(|e| (e.id, e.ordinal))
            .collect();
        assert_eq!(ids, vec![("zero2".to_string(), 1), ("cabc".to_string(), 2)]);
        conn.execute_batch("CREATE TABLE retired_canvases (wrong_schema TEXT)")
            .unwrap();
        assert!(retired(&store, "zero2").is_err());
        assert!(snapshot(&store, "").is_err());
        std::fs::write(
            &store,
            b"not a database, long enough to be read as a header ........................",
        )
        .unwrap();
        assert!(snapshot(&store, "").is_err());
        assert!(retired(&store, "zero2").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
