use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub const DEFAULT_ID: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub ordinal: u32,
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Non-default canvases in the registry. A store or table that does not exist
/// yet is an empty registry; any other failure is an error, so a busy store
/// never looks like every canvas having been removed.
pub fn read(store: &Path) -> Result<Vec<Entry>, String> {
    if !store.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    conn.busy_timeout(Duration::from_millis(500))
        .map_err(|e| e.to_string())?;
    let mut statement = match conn
        .prepare("SELECT id, ordinal FROM canvases WHERE id != 'default' ORDER BY ordinal")
    {
        Ok(statement) => statement,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, ordinal) = row.map_err(|e| e.to_string())?;
        match u32::try_from(ordinal) {
            Ok(ordinal) if ordinal > 0 && valid_id(&id) && id != DEFAULT_ID => {
                entries.push(Entry { id, ordinal })
            }
            _ => tracing::warn!(id, ordinal, "ignoring unusable canvas registry row"),
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_store_and_missing_table_are_empty() {
        let dir = std::env::temp_dir().join(format!("supervisor-registry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("user.db");
        let _ = std::fs::remove_file(&store);
        assert_eq!(read(&store), Ok(vec![]));
        let conn = Connection::open(&store).unwrap();
        conn.execute_batch("CREATE TABLE users (id TEXT)").unwrap();
        assert_eq!(read(&store), Ok(vec![]));
        conn.execute_batch(
            "CREATE TABLE canvases (id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL UNIQUE);
             INSERT INTO canvases VALUES ('default', 0), ('cabc', 2), ('bad/id', 3), ('neg', -1), ('zero2', 1);",
        )
        .unwrap();
        let ids: Vec<_> = read(&store)
            .unwrap()
            .into_iter()
            .map(|e| (e.id, e.ordinal))
            .collect();
        assert_eq!(ids, vec![("zero2".to_string(), 1), ("cabc".to_string(), 2)]);
        std::fs::write(
            &store,
            b"not a database, long enough to be read as a header ........................",
        )
        .unwrap();
        assert!(read(&store).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
