//! Import-as-new uses archive rows as data, never as a runnable database.

use super::BackupError;
use crate::history_projection::{HistoryOrigin, SHOWN};
use futures::TryStreamExt;
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use uuid::Uuid;

// Live OAuth subjects are limited to 255 bytes by OIDC, plus a namespace.
const MAX_HISTORIC_USER_ID_BYTES: usize = 512;
const MAX_METADATA_BYTES: usize = 4 * 1024;
const MAX_HISTORY_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROW_BYTES: usize = MAX_HISTORY_JSON_BYTES + MAX_METADATA_BYTES;
const MAX_PROJECTION_BYTES: usize = 128 * 1024 * 1024;
// Bound row count as well as payload bytes: even tiny rows have fixed costs
// in the projected index, attribution maps and relationship tracking.
const ROW_OVERHEAD: usize = 512;
const MAX_JSON_DEPTH: usize = 64;
const MAX_JSON_STRUCTURE: usize = 65_536;
const MAX_HISTORY_PARTS: usize = 4_096;

const POSITIONS: &str = "CREATE TABLE positions (
    canvas_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    x REAL NOT NULL,
    y REAL NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (canvas_id, node_id)
)";

/// Populate new files in caller-owned disposable storage. No input or host
/// database is modified. Both output files must be discarded on any error.
pub(super) async fn project(
    source: &Path,
    source_users: Option<&Path>,
    source_viz: Option<&Path>,
    runtime_out: &Path,
    viz_out: &Path,
    host: &SqlitePool,
) -> Result<(), BackupError> {
    let source = open_source(source).await?;
    let result = async {
        let mut decoded = Budget::default();
        let mut projected = Budget::default();
        check_version(&source, crate::db::LATEST_MIGRATION_ID, &mut decoded).await?;
        let archive = match source_users {
            Some(path) => {
                let users = open_source(path).await?;
                let result = async {
                    check_version(
                        &users,
                        crate::db::user_store::LATEST_USER_STORE_MIGRATION_ID,
                        &mut decoded,
                    )
                    .await?;
                    read_users(&users, "users", &mut decoded).await
                }
                .await;
                users.close().await;
                result?
            }
            None if columns(&source, "users").await?.is_some() => {
                read_users(&source, "users", &mut decoded).await?
            }
            // A runtime-only export of an already split installation can
            // carry its retired copy. A separate user member wins over it.
            None if columns(&source, "legacy_p2_users").await?.is_some() => {
                read_users(&source, "legacy_p2_users", &mut decoded).await?
            }
            None => HashMap::new(),
        };
        let host_names: HashMap<String, String> =
            sqlx::query_as("SELECT id, display_name FROM users")
                .fetch_all(host)
                .await?
                .into_iter()
                .collect();
        let mut names = Attribution::new(host_names, archive);
        let runtime = create_output(runtime_out).await?;
        let agents = async {
            crate::db::run_migrations(&runtime)
                .await
                .map_err(|error| match error {
                    crate::db::MigrationError::Sqlx(error) => BackupError::Sqlx(error),
                    crate::db::MigrationError::SchemaTooNew { found, max } => {
                        BackupError::SchemaTooNew { found, max }
                    }
                })?;
            let mut tx = runtime.begin().await?;
            let agents = project_agents(&source, &mut tx, &mut decoded, &mut projected).await?;
            project_history(
                &source,
                &mut tx,
                &agents,
                &mut names,
                &mut decoded,
                &mut projected,
            )
            .await?;
            tx.commit().await?;
            Ok::<_, BackupError>(agents)
        }
        .await;
        runtime.close().await;
        project_positions(source_viz, viz_out, &agents?, &mut decoded, &mut projected).await
    }
    .await;
    source.close().await;
    result
}

// sqlite3_prepare loads and parses the whole schema (and ANALYZE stats)
// before any SQL-level WHERE or LIMIT could bound it. Check the physical
// catalog first; no SQLite connection touches an archive before this passes.
const MAX_CATALOG_RECORD: usize = 64 * 1024;
const MAX_CATALOG_BYTES: usize = 1024 * 1024;
const MAX_CATALOG_DISK_BYTES: usize = 4 * 1024 * 1024;
const MAX_CATALOG_ROWS: usize = 1024;

fn catalog_error() -> BackupError {
    BackupError::IntegrityFailed
}

fn validate_catalog(path: &Path) -> Result<(), BackupError> {
    let mut file = std::fs::File::open(path)?;
    let mut header = [0; 100];
    file.read_exact(&mut header).map_err(|_| catalog_error())?;
    if &header[..16] != b"SQLite format 3\0" || !matches!(be_u32(&header[56..])?, 0 | 1) {
        return Err(catalog_error());
    }
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        n => usize::from(n),
    };
    let usable = page_size.saturating_sub(usize::from(header[20]));
    let file_bytes = file.metadata()?.len();
    if !(512..=65_536).contains(&page_size)
        || !page_size.is_power_of_two()
        || usable < 480
        || file_bytes % page_size as u64 != 0
    {
        return Err(catalog_error());
    }
    let page_count = u32::try_from(file_bytes / page_size as u64).map_err(|_| catalog_error())?;
    let mut reader = CatalogReader {
        file,
        page_size,
        usable,
        page_count,
        rows: 0,
        bytes: 0,
        seen: HashSet::new(),
    };
    let mut stats = Vec::new();
    reader.scan(1, |record| {
        if let Some(root) = validate_definition(record, page_count)? {
            stats.push(root);
        }
        Ok(())
    })?;
    for root in stats {
        // SQLite implicitly loads sqlite_stat1/stat4 during initialization.
        // Apply the same limits to the underlying ordinary rowid tables.
        reader.scan(root, |_| Ok(()))?;
    }
    Ok(())
}

struct CatalogReader {
    file: std::fs::File,
    page_size: usize,
    usable: usize,
    page_count: u32,
    rows: usize,
    bytes: usize,
    seen: HashSet<u32>,
}

impl CatalogReader {
    fn queue(&mut self, page: u32) -> Result<(), BackupError> {
        if page == 0 || page > self.page_count || !self.seen.insert(page) {
            return Err(catalog_error());
        }
        if self.seen.len() > MAX_CATALOG_DISK_BYTES / self.page_size {
            return Err(too_large(MAX_CATALOG_DISK_BYTES));
        }
        Ok(())
    }

    fn read_page(&mut self, number: u32, buf: &mut [u8]) -> Result<(), BackupError> {
        self.file.seek(SeekFrom::Start(
            u64::from(number - 1) * self.page_size as u64,
        ))?;
        self.file.read_exact(buf).map_err(|_| catalog_error())
    }

    fn scan(
        &mut self,
        root: u32,
        mut visit: impl FnMut(&[u8]) -> Result<(), BackupError>,
    ) -> Result<(), BackupError> {
        self.queue(root)?;
        let mut pending = vec![root];
        let mut page = vec![0; self.page_size];
        let mut overflow = vec![0; self.page_size];
        let mut record = Vec::new();
        while let Some(number) = pending.pop() {
            self.read_page(number, &mut page)?;
            let base = if number == 1 { 100 } else { 0 };
            let page = &page[..self.usable];
            let interior = match page[base] {
                0x05 => true,
                0x0d => false,
                _ => return Err(catalog_error()),
            };
            let count = usize::from(u16::from_be_bytes([page[base + 3], page[base + 4]]));
            let start = base + if interior { 12 } else { 8 };
            let end = start + count * 2;
            let pointers = page.get(start..end).ok_or_else(catalog_error)?;
            if interior {
                let right = be_u32(&page[base + 8..])?;
                self.queue(right)?;
                pending.push(right);
            }
            for entry in pointers.chunks_exact(2) {
                let offset = usize::from(u16::from_be_bytes([entry[0], entry[1]]));
                if offset < end {
                    return Err(catalog_error());
                }
                let mut cell = page.get(offset..).ok_or_else(catalog_error)?;
                if interior {
                    let child = be_u32(cell)?;
                    self.queue(child)?;
                    pending.push(child);
                    continue;
                }
                let size = usize::try_from(varint(&mut cell)?).map_err(|_| catalog_error())?;
                let _rowid = varint(&mut cell)?;
                if size > MAX_CATALOG_RECORD {
                    return Err(too_large(MAX_CATALOG_RECORD));
                }
                self.rows += 1;
                self.bytes += size;
                if self.rows > MAX_CATALOG_ROWS || self.bytes > MAX_CATALOG_BYTES {
                    return Err(too_large(MAX_CATALOG_BYTES));
                }
                // SQLite table leaf local/overflow split (format3 §1.6).
                let max_local = self.usable - 35;
                if size <= max_local {
                    visit(cell.get(..size).ok_or_else(catalog_error)?)?;
                    continue;
                }
                let min_local = (self.usable - 12) * 32 / 255 - 23;
                let surplus = min_local + (size - min_local) % (self.usable - 4);
                let local = if surplus <= max_local {
                    surplus
                } else {
                    min_local
                };
                record.clear();
                record.extend_from_slice(cell.get(..local).ok_or_else(catalog_error)?);
                let mut next = be_u32(&cell[local..])?;
                while record.len() < size {
                    self.queue(next)?;
                    self.read_page(next, &mut overflow)?;
                    next = be_u32(&overflow)?;
                    let copied = (size - record.len()).min(self.usable - 4);
                    record.extend_from_slice(&overflow[4..4 + copied]);
                }
                if next != 0 {
                    return Err(catalog_error());
                }
                visit(&record)?;
            }
        }
        Ok(())
    }
}

fn be_u32(bytes: &[u8]) -> Result<u32, BackupError> {
    let bytes = bytes.get(..4).ok_or_else(catalog_error)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn varint(input: &mut &[u8]) -> Result<u64, BackupError> {
    let mut value = 0;
    for shift in 0..9 {
        let (&byte, rest) = input.split_first().ok_or_else(catalog_error)?;
        *input = rest;
        if shift == 8 {
            return Ok((value << 8) | u64::from(byte));
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    unreachable!()
}

fn catalog_field<'a>(
    types: &mut &[u8],
    body: &mut &'a [u8],
) -> Result<(u64, &'a [u8]), BackupError> {
    let kind = varint(types)?;
    let len = match kind {
        0 | 8 | 9 => 0,
        1..=4 => kind,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => return Err(catalog_error()),
        _ => (kind - 12) / 2,
    };
    let len = usize::try_from(len).map_err(|_| catalog_error())?;
    if len > body.len() {
        return Err(catalog_error());
    }
    let (field, rest) = body.split_at(len);
    *body = rest;
    Ok((kind, field))
}

fn catalog_text<'a>(types: &mut &[u8], body: &mut &'a [u8]) -> Result<&'a str, BackupError> {
    let (kind, value) = catalog_field(types, body)?;
    if kind < 13 || kind % 2 == 0 || value.contains(&0) {
        return Err(catalog_error());
    }
    std::str::from_utf8(value).map_err(|_| catalog_error())
}

/// sqlite_schema is a five-column ordinary rowid table. Validate both object
/// kind/root and the declaration's first SQL tokens; a corrupt catalog can't
/// disguise a virtual declaration as a rooted ordinary table. No other SQL
/// grammar is ours to interpret: SQLite validates the admitted declarations.
fn validate_definition(record: &[u8], page_count: u32) -> Result<Option<u32>, BackupError> {
    let mut bytes = record;
    let end = usize::try_from(varint(&mut bytes)?).map_err(|_| catalog_error())?;
    let prefix = record.len() - bytes.len();
    let mut types = record.get(prefix..end).ok_or_else(catalog_error)?;
    let mut body = &record[end..];
    let kind = catalog_text(&mut types, &mut body)?;
    let name = catalog_text(&mut types, &mut body)?;
    let table = catalog_text(&mut types, &mut body)?;
    let (root_kind, root_bytes) = catalog_field(&mut types, &mut body)?;
    let root = match root_kind {
        8 => 0,
        9 => 1,
        1..=6 if root_bytes[0] & 0x80 == 0 => root_bytes
            .iter()
            .try_fold(0_u32, |acc, &byte| {
                acc.checked_mul(256)?.checked_add(u32::from(byte))
            })
            .ok_or_else(catalog_error)?,
        _ => return Err(catalog_error()),
    };
    let sql = if types == [0] {
        let _ = catalog_field(&mut types, &mut body)?;
        None
    } else {
        Some(catalog_text(&mut types, &mut body)?)
    };
    if !types.is_empty() || !body.is_empty() || name.is_empty() {
        return Err(catalog_error());
    }
    // Internal tables should not be indexed. An archive-supplied covering
    // index must not serve implicit statistics or authoritative schema reads.
    if kind == "index"
        && table
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sqlite_"))
    {
        return Err(catalog_error());
    }
    let rooted = (2..=page_count).contains(&root);
    let valid = match (kind, sql) {
        ("table", Some(sql)) => rooted && declaration(sql, &["CREATE", "TABLE"]),
        ("index", None) => rooted, // automatic PRIMARY KEY/UNIQUE index
        ("index", Some(sql)) => {
            rooted
                && (declaration(sql, &["CREATE", "INDEX"])
                    || declaration(sql, &["CREATE", "UNIQUE", "INDEX"]))
        }
        ("view", Some(sql)) => root == 0 && declaration(sql, &["CREATE", "VIEW"]),
        ("trigger", Some(sql)) => root == 0 && declaration(sql, &["CREATE", "TRIGGER"]),
        _ => false,
    };
    if !valid {
        return Err(catalog_error());
    }
    if let Some(expected) = implicit_stats_ddl(name) {
        // ANALYZE emits these fixed definitions. Implicit stats reads must
        // not resolve a view, generated column, or custom default.
        if kind != "table" || !sql.is_some_and(|sql| sql.eq_ignore_ascii_case(expected)) {
            return Err(catalog_error());
        }
        return Ok(Some(root));
    }
    Ok(None)
}

// Bundled SQLite loads stat1/stat4 while initializing a schema. Legacy
// sqlite_stat3 is obsolete and is not read on open.
fn implicit_stats_ddl(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("sqlite_stat1") {
        Some("CREATE TABLE sqlite_stat1(tbl,idx,stat)")
    } else if name.eq_ignore_ascii_case("sqlite_stat4") {
        Some("CREATE TABLE sqlite_stat4(tbl,idx,neq,nlt,ndlt,sample)")
    } else {
        None
    }
}

fn declaration(mut sql: &str, keywords: &[&str]) -> bool {
    for keyword in keywords {
        loop {
            sql = sql.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
            if let Some(comment) = sql.strip_prefix("/*") {
                let Some((_, rest)) = comment.split_once("*/") else {
                    return false;
                };
                sql = rest;
            } else if let Some(comment) = sql.strip_prefix("--") {
                let Some((_, rest)) = comment.split_once('\n') else {
                    return false;
                };
                sql = rest;
            } else {
                break;
            }
        }
        let end = sql
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || !b.is_ascii()))
            .unwrap_or(sql.len());
        if !sql[..end].eq_ignore_ascii_case(keyword) {
            return false;
        }
        sql = &sql[end..];
    }
    true
}

async fn open_source(path: &Path) -> Result<SqlitePool, BackupError> {
    let catalog_path = path.to_owned();
    tokio::task::spawn_blocking(move || validate_catalog(&catalog_path))
        .await
        .map_err(|_| catalog_error())??;
    SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                let mut handle = conn.lock_handle().await?;
                let db = handle.as_raw_handle().as_ptr();
                // SAFETY: the SQLx handle guard suspends the connection worker while
                // these connection-local limits are set. No source SQL has run:
                // the options below emit only SET pragmas that do not load schema.
                unsafe {
                    libsqlite3_sys::sqlite3_limit(
                        db,
                        libsqlite3_sys::SQLITE_LIMIT_LENGTH,
                        (MAX_ROW_BYTES + MAX_METADATA_BYTES) as i32,
                    );
                    libsqlite3_sys::sqlite3_limit(
                        db,
                        libsqlite3_sys::SQLITE_LIMIT_SQL_LENGTH,
                        MAX_CATALOG_RECORD as i32,
                    );
                }
                Ok(())
            })
        })
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                // The extracted file is held in a private directory and
                // cannot have sidecars. Never recover an archive's journal.
                .immutable(true)
                .row_buffer_size(1)
                .pragma("temp_store", "FILE")
                .pragma("trusted_schema", "OFF")
                .pragma("query_only", "ON"),
        )
        .await
        .map_err(bad_source)
}

async fn create_output(path: &Path) -> Result<SqlitePool, BackupError> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .foreign_keys(true)
                .journal_mode(SqliteJournalMode::Delete),
        )
        .await?)
}

fn bad_source(_: sqlx::Error) -> BackupError {
    BackupError::IntegrityFailed
}

fn write_row_error(error: sqlx::Error) -> BackupError {
    if error
        .as_database_error()
        .is_some_and(|error| error.is_unique_violation())
    {
        // An ordinary archive table need not have trusted PK/UNIQUE constraints.
        BackupError::IntegrityFailed
    } else {
        error.into()
    }
}

async fn columns(db: &SqlitePool, table: &str) -> Result<Option<HashSet<String>>, BackupError> {
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT type FROM main.sqlite_schema NOT INDEXED WHERE name = ? COLLATE BINARY",
    )
    .bind(table)
    .fetch_optional(db)
    .await
    .map_err(bad_source)?;
    match kind.as_deref() {
        None => return Ok(None),
        Some("table") => (), // preflight already verified the physical root and CREATE TABLE
        _ => return Err(catalog_error()),
    }
    // Do not introspect archive views or unrelated tables. Generated columns
    // are rejected before even selecting from an admitted ordinary table.
    let pragma = match table {
        "agents" => "PRAGMA main.table_xinfo('agents')",
        "agent_history" => "PRAGMA main.table_xinfo('agent_history')",
        "users" => "PRAGMA main.table_xinfo('users')",
        "legacy_p2_users" => "PRAGMA main.table_xinfo('legacy_p2_users')",
        "schema_migrations" => "PRAGMA main.table_xinfo('schema_migrations')",
        "positions" => "PRAGMA main.table_xinfo('positions')",
        _ => return Err(catalog_error()),
    };
    let mut rows = sqlx::query(pragma).fetch(db);
    let mut fields = HashSet::new();
    while let Some(row) = rows.try_next().await.map_err(bad_source)? {
        if row.try_get::<i64, _>("hidden").map_err(bad_source)? != 0 {
            return Err(catalog_error());
        }
        fields.insert(row.try_get("name").map_err(bad_source)?);
    }
    Ok(Some(fields))
}

fn require_fields(
    fields: Option<HashSet<String>>,
    required: &[&str],
) -> Result<HashSet<String>, BackupError> {
    fields
        .filter(|fields| required.iter().all(|field| fields.contains(*field)))
        .ok_or(BackupError::IntegrityFailed)
}

struct Budget(usize);

impl Default for Budget {
    fn default() -> Self {
        Self(MAX_PROJECTION_BYTES)
    }
}

impl Budget {
    fn charge(&mut self, bytes: usize) -> Result<(), BackupError> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or_else(|| too_large(MAX_PROJECTION_BYTES))?;
        Ok(())
    }
}

fn too_large(cap: usize) -> BackupError {
    BackupError::TooLarge { cap: cap as u64 }
}

#[derive(Clone, Copy)]
enum Field {
    Text(&'static str, usize),
    OptionalText(&'static str),
    Integer(&'static str),
    Coordinate(&'static str),
}

/// Measure plain column values without exporting them to SQLx. In a UTF-8
/// SQLite DB octet_length(column) can use the record's stored byte count; it
/// does not require loading the string or blob. A full scan is deliberate:
/// aggregate bounds must apply before fetching or sorting any payload rows.
/// Table and column expressions are internal literals, never archive data.
async fn preflight_rows(
    source: &SqlitePool,
    table: &str,
    fields: &[Field],
    budget: &mut Budget,
) -> Result<(), BackupError> {
    let mut invalid = String::from("0");
    let mut field_caps = String::new();
    let mut bytes = String::from("0");
    for &field in fields {
        let (name, types, cap) = match field {
            Field::Text(name, cap) => (name, "'text'", Some(cap)),
            Field::OptionalText(name) => (name, "'text', 'null'", Some(MAX_METADATA_BYTES)),
            Field::Integer(name) => (name, "'integer'", None),
            Field::Coordinate(name) => (name, "'real', 'integer', 'null'", None),
        };
        invalid.push_str(&format!(" OR typeof({name}) NOT IN ({types})"));
        if let Some(cap) = cap {
            field_caps.push_str(&format!(" WHEN octet_length({name}) > {cap} THEN {cap}"));
            bytes.push_str(&format!(" + COALESCE(octet_length({name}), 0)"));
        }
    }
    let field_cap = if field_caps.is_empty() {
        "0".to_owned()
    } else {
        format!("CASE {field_caps} ELSE 0 END")
    };
    let sql = format!(
        "SELECT COALESCE(MAX({invalid}), 0), COALESCE(MAX({field_cap}), 0),
                COALESCE(MAX({bytes}), 0), COALESCE(SUM({bytes} + {ROW_OVERHEAD}), 0)
         FROM main.{table} NOT INDEXED",
    );
    let (wrong_type, field_cap, row_bytes, total): (bool, i64, i64, i64) = sqlx::query_as(&sql)
        .fetch_one(source)
        .await
        .map_err(bad_source)?;
    if wrong_type {
        return Err(BackupError::IntegrityFailed);
    }
    if field_cap != 0 {
        return Err(BackupError::TooLarge {
            cap: field_cap as u64,
        });
    }
    if row_bytes > MAX_ROW_BYTES as i64 {
        return Err(too_large(MAX_ROW_BYTES));
    }
    budget.charge(usize::try_from(total).map_err(|_| too_large(MAX_PROJECTION_BYTES))?)
}

async fn check_version(db: &SqlitePool, max: i64, budget: &mut Budget) -> Result<(), BackupError> {
    if let Some(fields) = columns(db, "schema_migrations").await? {
        require_fields(Some(fields), &["id"])?;
        preflight_rows(db, "schema_migrations", &[Field::Integer("id")], budget).await?;
        let found = sqlx::query_scalar(
            "SELECT COALESCE(MAX(id), 0) FROM main.schema_migrations NOT INDEXED",
        )
        .fetch_one(db)
        .await
        .map_err(bad_source)?;
        if found > max {
            return Err(BackupError::SchemaTooNew { found, max });
        }
    }
    Ok(())
}

async fn read_users(
    source: &SqlitePool,
    table: &'static str,
    budget: &mut Budget,
) -> Result<HashMap<String, String>, BackupError> {
    require_fields(columns(source, table).await?, &["id", "display_name"])?;
    preflight_rows(
        source,
        table,
        &[
            Field::Text("id", MAX_HISTORIC_USER_ID_BYTES),
            Field::Text("display_name", MAX_METADATA_BYTES),
        ],
        budget,
    )
    .await?;
    let query = format!("SELECT id, display_name FROM main.{table} NOT INDEXED");
    let mut rows = sqlx::query_as::<_, (String, String)>(&query).fetch(source);
    let mut names = HashMap::new();
    while let Some((id, name)) = rows.try_next().await.map_err(bad_source)? {
        if id.is_empty() || names.insert(id, display_label(&name)).is_some() {
            return Err(BackupError::IntegrityFailed);
        }
    }
    Ok(names)
}

#[derive(sqlx::FromRow)]
struct AgentRow {
    id: String,
    title: String,
    role: Option<String>,
    workstream: Option<String>,
    parent_id: Option<String>,
    ephemeral_parent_id: Option<String>,
    last_activity: i64,
    created_at: i64,
}

async fn project_agents(
    source: &SqlitePool,
    out: &mut SqliteConnection,
    decoded: &mut Budget,
    projected: &mut Budget,
) -> Result<HashSet<String>, BackupError> {
    let fields = require_fields(
        columns(source, "agents").await?,
        &[
            "id",
            "title",
            "role",
            "workstream",
            "parent_id",
            "last_activity",
            "created_at",
        ],
    )?;
    let fork_parent = if fields.contains("ephemeral_parent_id") {
        "ephemeral_parent_id"
    } else {
        "NULL"
    };
    preflight_rows(
        source,
        "agents",
        &[
            Field::Text("id", 36),
            Field::Text("title", MAX_METADATA_BYTES),
            Field::OptionalText("role"),
            Field::OptionalText("workstream"),
            Field::OptionalText("parent_id"),
            Field::OptionalText(fork_parent),
            Field::Integer("last_activity"),
            Field::Integer("created_at"),
        ],
        decoded,
    )
    .await?;
    let query = format!(
        "SELECT id, title, role, workstream, parent_id, {fork_parent} AS ephemeral_parent_id,
                last_activity, created_at FROM main.agents NOT INDEXED"
    );
    let mut agents = HashSet::new();
    let mut links = Vec::new();
    let mut rows = sqlx::query_as::<_, AgentRow>(&query).fetch(source);
    while let Some(row) = rows.try_next().await.map_err(bad_source)? {
        // Agent ids are used as path components on restore. Only the emitted
        // runtime UUID spelling is safe to carry over as-is.
        let valid_id = Uuid::parse_str(&row.id).is_ok_and(|uuid| uuid.to_string() == row.id);
        if !valid_id
            || crate::db::validate_agent_title(&row.title).is_err()
            || !agents.insert(row.id.clone())
        {
            return Err(BackupError::IntegrityFailed);
        }
        projected.charge(
            ROW_OVERHEAD
                + row.id.len()
                + row.title.len()
                + text_len(&row.role)
                + text_len(&row.workstream)
                + text_len(&row.parent_id)
                + text_len(&row.ephemeral_parent_id),
        )?;
        sqlx::query(
            "INSERT INTO agents (id, title, role, workstream, status, last_activity, created_at)
             VALUES (?, ?, ?, ?, 'terminated', ?, ?)",
        )
        .bind(&row.id)
        .bind(row.title)
        .bind(row.role)
        .bind(row.workstream)
        .bind(row.last_activity)
        .bind(row.created_at)
        .execute(&mut *out)
        .await
        .map_err(write_row_error)?;
        if row.parent_id.is_some() || row.ephemeral_parent_id.is_some() {
            links.push((row.id, row.parent_id, row.ephemeral_parent_id));
        }
    }
    for (child, parent, ephemeral) in links {
        let is_parent = |id: &String| id != &child && agents.contains(id);
        // Dropping a dangling fork parent would turn the fork into a
        // restorable persistent agent. Treat a broken fork link as invalid.
        if ephemeral.as_ref().is_some_and(|id| !is_parent(id)) {
            return Err(BackupError::IntegrityFailed);
        }
        sqlx::query("UPDATE agents SET parent_id = ?, ephemeral_parent_id = ? WHERE id = ?")
            .bind(parent.filter(is_parent))
            .bind(ephemeral)
            .bind(child)
            .execute(&mut *out)
            .await?;
    }
    Ok(agents)
}

fn text_len(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

#[derive(sqlx::FromRow)]
struct HistoryRow {
    seq: i64,
    id: String,
    agent_id: String,
    message_json: String,
    from_label: Option<String>,
    origin: Option<String>,
    created_at: i64,
}

async fn project_history(
    source: &SqlitePool,
    out: &mut SqliteConnection,
    agents: &HashSet<String>,
    names: &mut Attribution,
    decoded: &mut Budget,
    projected: &mut Budget,
) -> Result<(), BackupError> {
    let fields = require_fields(
        columns(source, "agent_history").await?,
        &["id", "agent_id", "message_json", "from_label", "created_at"],
    )?;
    let order = if fields.contains("seq") {
        "seq"
    } else if fields
        .iter()
        .all(|column| !column.eq_ignore_ascii_case("_rowid_"))
    {
        "_rowid_"
    } else {
        return Err(BackupError::IntegrityFailed);
    };
    let origin = if fields.contains("origin") {
        "origin"
    } else {
        "NULL"
    };
    preflight_rows(
        source,
        "agent_history",
        &[
            Field::Integer(order),
            Field::Text("id", MAX_METADATA_BYTES),
            Field::Text("agent_id", 36),
            Field::Text("message_json", MAX_HISTORY_JSON_BYTES),
            Field::OptionalText("from_label"),
            Field::OptionalText(origin),
            Field::Integer("created_at"),
        ],
        decoded,
    )
    .await?;
    let query = format!(
        "SELECT {order} AS seq, id, agent_id, message_json, from_label, {origin} AS origin, created_at
         FROM main.agent_history NOT INDEXED ORDER BY {order}",
    );
    let mut rows = sqlx::query_as::<_, HistoryRow>(&query).fetch(source);
    let mut previous = 0;
    let mut seq = 0_i64;
    while let Some(row) = rows.try_next().await.map_err(bad_source)? {
        if !agents.contains(&row.agent_id) || row.seq <= previous {
            return Err(BackupError::IntegrityFailed);
        }
        previous = row.seq;
        // Only relative order is archived. A fresh dense sequence cannot
        // exhaust the target AUTOINCREMENT counter, even at source i64::MAX.
        seq += 1;
        check_json_shape(&row.message_json)?;
        let raw: Value =
            serde_json::from_str(&row.message_json).map_err(|_| BackupError::IntegrityFailed)?;
        let original_label = row.from_label.as_deref();
        let origin = HistoryOrigin::persisted(row.origin.as_deref(), original_label, None, &raw);
        let from = match original_label {
            Some(label) if label == "user" || label.starts_with("user:") => {
                Some(names.archived_label(label.strip_prefix("user:").unwrap_or(""))?)
            }
            _ if origin == HistoryOrigin::User => Some(names.archived_label("")?),
            Some(label @ ("system" | "self" | "self:delivered")) => Some(label.to_owned()),
            Some(label) => label.split_once(':').and_then(|(id, title)| {
                agents
                    .contains(id)
                    .then(|| format!("{id}:{}", display_label(title)))
            }),
            None => None,
        };
        let transcript = transcript(&raw)?;
        projected.charge(
            ROW_OVERHEAD
                + row.id.len()
                + row.agent_id.len()
                + transcript.len()
                + text_len(&from)
                + origin.as_str().len(),
        )?;
        sqlx::query(
            "INSERT INTO agent_history (seq, id, agent_id, message_json, from_label, origin, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(seq)
        .bind(row.id)
        .bind(row.agent_id)
        .bind(transcript)
        .bind(from)
        .bind(origin.as_str())
        .bind(row.created_at)
        .execute(&mut *out)
        .await
        .map_err(write_row_error)?;
    }
    Ok(())
}

/// Count structural tokens outside strings before building a recursive Value.
/// serde_json remains responsible for the actual grammar and UTF-8 decoding.
fn check_json_shape(raw: &str) -> Result<(), BackupError> {
    let (mut in_string, mut escaped) = (false, false);
    let (mut depth, mut structure) = (0_usize, 0);
    for byte in raw.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                structure += 1;
            }
            b'}' | b']' => depth = depth.checked_sub(1).ok_or(BackupError::IntegrityFailed)?,
            b',' | b':' => structure += 1,
            _ => (),
        }
        if depth > MAX_JSON_DEPTH || structure > MAX_JSON_STRUCTURE {
            return Err(BackupError::IntegrityFailed);
        }
    }
    Ok(())
}

struct BoundedJson(Vec<u8>);

impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_HISTORY_JSON_BYTES - self.0.len() {
            return Err(io::Error::other("archive transcript too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn transcript(raw: &Value) -> Result<String, BackupError> {
    #[derive(serde::Serialize)]
    struct Text<'a> {
        #[serde(rename = "Text")]
        text: Cow<'a, str>,
    }

    #[derive(serde::Serialize)]
    struct Transcript<'a> {
        role: &'static str,
        content: Vec<Text<'a>>,
    }

    let role = match raw.get("role").and_then(Value::as_str) {
        Some(role) if role.eq_ignore_ascii_case("system") => "System",
        Some(role) if role.eq_ignore_ascii_case("user") => "User",
        Some(role) if role.eq_ignore_ascii_case("assistant") => "Assistant",
        Some(role) if role.eq_ignore_ascii_case("tool") => "Tool",
        _ => return Err(BackupError::IntegrityFailed),
    };
    let content = raw.get(SHOWN).or_else(|| raw.get("content"));
    let content = content.ok_or(BackupError::IntegrityFailed)?;
    let parts: &[Value] = match content {
        Value::Array(parts) if parts.len() <= MAX_HISTORY_PARTS => parts,
        Value::Array(_) => return Err(BackupError::IntegrityFailed),
        part => std::slice::from_ref(part),
    };
    let mut result = Transcript {
        role,
        content: Vec::new(),
    };
    let mut remaining = MAX_HISTORY_JSON_BYTES;
    const FILE: &str = "[File: ";
    const ARCHIVED_FILE: &str = "[Archived file: ";
    for part in parts {
        if let Some(body) = part.as_str().or_else(|| {
            part.get("Text")
                .or_else(|| part.get("text"))
                .and_then(Value::as_str)
        }) {
            let matches = body.matches(FILE).count();
            let bytes = body.len() + matches * (ARCHIVED_FILE.len() - FILE.len());
            remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| too_large(MAX_HISTORY_JSON_BYTES))?;
            // File markers are active client attachment references, even in
            // otherwise plain prose. Keep the readable words, not the link.
            let text = if matches == 0 {
                Cow::Borrowed(body)
            } else {
                Cow::Owned(body.replace(FILE, ARCHIVED_FILE))
            };
            result.content.push(Text { text });
        }
    }
    // Build only known fields: history stamping doesn't clear an unlinked
    // message_id or a fake from/msg_type already embedded in the JSON. Check
    // the serialized size too: JSON escaping and framing add bytes.
    let mut output = BoundedJson(Vec::new());
    serde_json::to_writer(&mut output, &result).map_err(|_| too_large(MAX_HISTORY_JSON_BYTES))?;
    String::from_utf8(output.0).map_err(|_| BackupError::IntegrityFailed)
}

fn display_label(raw: &str) -> String {
    let value: String = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| if ch == ':' { '：' } else { ch })
        .take(crate::api::auth::MAX_DISPLAY_NAME_LEN)
        .collect();
    if value.is_empty() {
        "Person".to_owned()
    } else {
        value
    }
}

struct Attribution {
    host: HashMap<String, String>,
    archive: HashMap<String, String>,
    occupied: HashSet<String>,
    reserved: HashSet<String>,
    labels: HashMap<String, String>,
    next_suffix: HashMap<String, u64>,
}

impl Attribution {
    fn new(host: HashMap<String, String>, archive: HashMap<String, String>) -> Self {
        let occupied = host
            .values()
            .map(|name| display_label(name).to_lowercase())
            .chain(["system".into()])
            .collect();
        let reserved = archive.values().map(|name| name.to_lowercase()).collect();
        Self {
            host,
            archive,
            occupied,
            reserved,
            labels: HashMap::new(),
            next_suffix: HashMap::new(),
        }
    }

    fn archived_label(&mut self, rest: &str) -> Result<String, BackupError> {
        // Find the longest known id, including namespaced hosted ids. The
        // rendered label may itself contain ':'; it isn't an identity source.
        let known = |id| self.archive.contains_key(id) || self.host.contains_key(id);
        let (key, fallback) = if rest.len() <= MAX_HISTORIC_USER_ID_BYTES && known(rest) {
            (rest, "Person")
        } else if let Some(index) = rest
            .match_indices(':')
            .map(|(i, _)| i)
            .take_while(|&i| i <= MAX_HISTORIC_USER_ID_BYTES)
            .filter(|&i| known(&rest[..i]))
            .last()
        {
            (&rest[..index], &rest[index + 1..])
        } else {
            rest.rsplit_once(':').unwrap_or((rest, "Person"))
        };
        if key.len() > MAX_HISTORIC_USER_ID_BYTES {
            return Err(BackupError::IntegrityFailed);
        }
        if let Some(label) = self.labels.get(key) {
            return Ok(label.clone());
        }
        let display = if let Some(host_name) = self.host.get(key).filter(|_| key != "system") {
            display_label(host_name)
        } else {
            let archived = self.archive.get(key);
            let base = archived.cloned().unwrap_or_else(|| display_label(fallback));
            let normalized = base.to_lowercase();
            if (archived.is_some() || !self.reserved.contains(&normalized))
                && self.occupied.insert(normalized.clone())
            {
                base
            } else {
                let next = self.next_suffix.entry(normalized).or_insert(2);
                loop {
                    let suffix = format!("-{next}");
                    *next += 1;
                    let len = crate::api::auth::MAX_DISPLAY_NAME_LEN - suffix.len();
                    let shortened: String = base.chars().take(len).collect();
                    let candidate = format!("{shortened}{suffix}");
                    let normalized = candidate.to_lowercase();
                    if !self.reserved.contains(&normalized) && self.occupied.insert(normalized) {
                        break candidate;
                    }
                }
            }
        };
        // Hosted auth namespaces its subjects, and open auth emits bare UUIDs.
        // This synthetic id never grants admission, even for a matched host id.
        let id = loop {
            let id = format!("archive-{}", Uuid::new_v4());
            if !self.host.contains_key(&id) {
                break id;
            }
        };
        let label = format!("user:{id}:{display}");
        self.labels.insert(key.to_owned(), label.clone());
        Ok(label)
    }
}

async fn project_positions(
    source: Option<&Path>,
    out: &Path,
    agents: &HashSet<String>,
    decoded: &mut Budget,
    projected: &mut Budget,
) -> Result<(), BackupError> {
    let positions = create_output(out).await?;
    let result = async {
        sqlx::query(POSITIONS).execute(&positions).await?;
        if let Some(path) = source {
            let source = open_source(path).await?;
            let result = async {
                require_fields(columns(&source, "positions").await?, &["canvas_id", "node_id", "x", "y"])?;
                preflight_rows(&source, "positions", &[
                    Field::Text("canvas_id", MAX_METADATA_BYTES),
                    Field::Text("node_id", MAX_METADATA_BYTES),
                    Field::Coordinate("x"),
                    Field::Coordinate("y"),
                ], decoded).await?;
                let mut tx = positions.begin().await?;
                let mut rows = sqlx::query_as::<_, (String, Option<f64>, Option<f64>)>(
                    "SELECT node_id, x, y FROM main.positions NOT INDEXED WHERE canvas_id = 'default' COLLATE BINARY",
                )
                .fetch(&source);
                while let Some((id, x, y)) = rows.try_next().await.map_err(bad_source)? {
                    let (Some(x), Some(y)) = (x, y) else { continue; };
                    if !x.is_finite() || !y.is_finite() || !agents.contains(&id) {
                        continue;
                    }
                    projected.charge(ROW_OVERHEAD + id.len())?;
                    sqlx::query("INSERT INTO positions (canvas_id, node_id, x, y) VALUES ('default', ?, ?, ?)")
                        .bind(id).bind(x).bind(y).execute(&mut *tx).await.map_err(write_row_error)?;
                }
                tx.commit().await?;
                Ok::<_, BackupError>(())
            }.await;
            source.close().await;
            result?;
        }
        Ok(())
    }.await;
    positions.close().await;
    result
}

#[cfg(test)]
mod tests;
