use std::sync::Arc;

use parking_lot::Mutex;

use crate::protocol::Position;

// rusqlite Connection is Send not Sync; parking_lot avoids lock poisoning on panic.
pub type Db = Arc<Mutex<rusqlite::Connection>>;

/// Default SQLite path (cwd-relative) when `VIZ_DB_PATH` is not set.
const DEFAULT_DB_PATH: &str = "viz-server.db";

/// Opens/creates the SQLite DB + runs migrations. Path from `VIZ_DB_PATH`
/// (Fly tenants: root-only volume, container layer wiped on redeploy), else cwd.
pub fn init_db() -> Db {
    let db_path = std::env::var("VIZ_DB_PATH").unwrap_or_else(|_| DEFAULT_DB_PATH.to_string());

    // Runtime stages `{db_path}.import`; swap in before opening (mirrors runtime boot).
    apply_staged_import(&db_path);

    let conn = rusqlite::Connection::open(&db_path)
        .unwrap_or_else(|e| panic!("failed to open viz-server SQLite database at {db_path}: {e}"));

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS positions (
            canvas_id  TEXT NOT NULL,
            node_id    TEXT NOT NULL,
            x          REAL NOT NULL,
            y          REAL NOT NULL,
            updated_at TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (canvas_id, node_id)
        );",
    )
    .expect("failed to create positions table");

    tracing::info!("SQLite database ready at {db_path}");
    Arc::new(Mutex::new(conn))
}

/// Swaps staged `{db_path}.import` into place; best-effort, keeps old DB on failure.
fn apply_staged_import(db_path: &str) {
    let staged = format!("{db_path}.import");
    if !std::path::Path::new(&staged).exists() {
        return;
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = format!("{db_path}{suffix}");
        if std::path::Path::new(&p).exists() {
            if let Err(e) = std::fs::remove_file(&p) {
                tracing::error!("failed to remove {p} during positions import: {e}");
                return;
            }
        }
    }
    match std::fs::rename(&staged, db_path) {
        Ok(()) => tracing::info!("applied staged positions import at {db_path}"),
        Err(e) => tracing::error!("failed to apply staged positions import: {e}"),
    }
}

/// Fetch all positions for a canvas.
pub fn get_positions(db: &Db, canvas_id: &str) -> Vec<Position> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare("SELECT node_id, x, y FROM positions WHERE canvas_id = ?1")
        .expect("failed to prepare get_positions");
    stmt.query_map(rusqlite::params![canvas_id], |row| {
        Ok(Position {
            node_id: row.get(0)?,
            x: row.get(1)?,
            y: row.get(2)?,
        })
    })
    .expect("failed to query positions")
    .filter_map(|r| r.ok())
    .collect()
}

/// Insert or update a node's position.
pub fn set_position(db: &Db, canvas_id: &str, node_id: &str, x: f64, y: f64) {
    let conn = db.lock();
    conn.execute(
        "INSERT INTO positions (canvas_id, node_id, x, y, updated_at)
         VALUES (?1, ?2, ?3, ?4, datetime('now'))
         ON CONFLICT (canvas_id, node_id)
         DO UPDATE SET x = excluded.x, y = excluded.y, updated_at = excluded.updated_at",
        rusqlite::params![canvas_id, node_id, x, y],
    )
    .expect("failed to upsert position");
}
