use std::sync::Arc;

use parking_lot::Mutex;

use crate::protocol::Position;

// rusqlite's `Connection` is `Send` but not `Sync`, so we still need a Mutex
// to share it across tasks. We use `parking_lot::Mutex` instead of `std::sync::Mutex`
// to avoid lock-poisoning panics — a panic while holding the DB lock should not
// take down every subsequent position upsert.
pub type Db = Arc<Mutex<rusqlite::Connection>>;

const DB_PATH: &str = "viz-server.db";

/// Open (or create) the SQLite database and run migrations.
pub fn init_db() -> Db {
    let conn =
        rusqlite::Connection::open(DB_PATH).expect("failed to open viz-server SQLite database");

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

    tracing::info!("SQLite database ready at {DB_PATH}");
    Arc::new(Mutex::new(conn))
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
