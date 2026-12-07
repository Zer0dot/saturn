//! Import-as-new uses archive rows as data, never as a runnable database.

use super::BackupError;
use crate::history_projection::HistoryOrigin;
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
    let content = raw.get("content").ok_or(BackupError::IntegrityFailed)?;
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
mod tests {
    use super::*;
    use crate::db::{self, AgentStatus, HistoryOrder};
    use serde_json::json;

    const PARENT: &str = "00000000-0000-4000-8000-000000000001";
    const CHILD: &str = "00000000-0000-4000-8000-000000000002";
    const OTHER: &str = "00000000-0000-4000-8000-000000000003";

    async fn seed_agent(pool: &SqlitePool, id: &str, title: &str) {
        sqlx::query(
            "INSERT INTO agents (id, title, role, workstream, status, model, system_prompt,
              last_activity, created_at) VALUES (?, ?, 'Planning', 'Workshop', 'executing',
              'fixture-model', 'fixture prompt', 123, 10)",
        )
        .bind(id)
        .bind(title)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn host(dir: &Path) -> SqlitePool {
        let config = crate::config::DatabaseConfig {
            path: dir.join("host-runtime.db").display().to_string(),
            ..Default::default()
        };
        let path = dir.join("host-users.db");
        db::user_store::open(&config, path.to_str(), "default")
            .await
            .unwrap()
    }

    async fn insert_history(pool: &SqlitePool, agent: &str, seq: i64, label: &str, json: &Value) {
        sqlx::query(
            "INSERT INTO agent_history (rowid,id,agent_id,message_json,message_id,from_label,created_at)
             VALUES (?, ?, ?, ?, 'fixture-message', ?, 100 - ?)",
        )
        .bind(seq).bind(format!("entry-{seq}")).bind(agent).bind(json.to_string())
        .bind(label).bind(seq).execute(pool).await.unwrap();
    }

    #[tokio::test]
    async fn projects_current_archive_without_identity_admission_or_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let host = host(dir.path()).await;
        sqlx::query(
            "INSERT INTO us.users (id, display_name, created_at) VALUES
             ('google:111', 'Host display: current', 0), ('google:222', 'tEaM', 0)",
        )
        .execute(&host)
        .await
        .unwrap();

        let live_users = path("live-users.db");
        let archive = db::user_store::open(
            &crate::config::DatabaseConfig {
                path: path("live-runtime.db").display().to_string(),
                ..Default::default()
            },
            live_users.to_str(),
            "default",
        )
        .await
        .unwrap();
        seed_agent(&archive, PARENT, "Parent").await;
        seed_agent(&archive, CHILD, "Child").await;
        seed_agent(&archive, OTHER, "Other").await;
        sqlx::raw_sql(
            "INSERT INTO us.users (id, display_name, created_at) VALUES
                 ('google:111', 'Archive owner', 0), ('google:333', 'Team', 0), ('u4', 'Team-2', 0);
             INSERT INTO main.legacy_p2_users (id, display_name, created_at)
                 VALUES ('google:333', 'Outdated identity', 0);
             INSERT INTO callbacks (id, sender_kind, sender_id, question, created_at)
                 VALUES ('callback', 'user', 'google:333', 'do not ask', 0);
             INSERT INTO settings (key, value) VALUES ('archived-setting', 'do not inherit');
             INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
                 VALUES ('cred', 'google:333', 'archive secret', x'00', 0);
             INSERT INTO integrations (id,kind,node_type,title,created_by_kind,created_by_id,created_at,updated_at,next_fire_at)
                 VALUES ('scheduled','schedule','schedule','launch','user','google:333',0,0,1),
                        ('watching','watcher','watcher','poll','user','google:333',0,0,1);
             CREATE TABLE archive_owned (id INTEGER PRIMARY KEY);
             CREATE TRIGGER archive_trigger AFTER UPDATE ON agents BEGIN
                 INSERT INTO archive_owned VALUES (NULL);
             END;",
        ).execute(&archive).await.unwrap();
        sqlx::query(
            "UPDATE agents SET parent_id = ?1, ephemeral_parent_id = ?1,
              auto_terminate_after_callback = 1, spawn_callback_id = 'callback',
              ephemeral_history_snapshot_rowid = 5, avatar_path = '/fixture/avatar',
              skill_scout_model = 'fixture-model', reasoning_effort = 'high'
              WHERE id = ?2",
        )
        .bind(PARENT)
        .bind(CHILD)
        .execute(&archive)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages (id, to_agent, msg_type, payload, processed, created_at, sender_kind, sender_id)
             VALUES ('fixture-message', ?1, 'standard', 'old delivery', 1, 0, 'user', 'google:111'),
                    ('queued', ?1, 'standard', 'do not dispatch', 0, 0, 'user', 'google:333')",
        ).bind(CHILD).execute(&archive).await.unwrap();
        sqlx::query("INSERT INTO agent_host_grant VALUES (?, 'fixture.invalid', '192.0.2.1', 0)")
            .bind(CHILD)
            .execute(&archive)
            .await
            .unwrap();
        sqlx::query("INSERT INTO file_reads VALUES (?, '/fixture/path', 'fixture-hash', 0)")
            .bind(CHILD)
            .execute(&archive)
            .await
            .unwrap();
        sqlx::query("INSERT INTO agent_integrations VALUES ('attached', ?, 'scheduled', 0)")
            .bind(CHILD)
            .execute(&archive)
            .await
            .unwrap();
        let archive_user_text = json!({
            "role": "User", "content": [{"Text": "historic [File: report.txt (text/plain)]"},
                {"Binary": {"source": {"Url": "https://fixture.invalid/path"}}},
                {"ToolCall": {"fn_name": "ignored"}}],
            "from": "user:google:111:forged", "message_id": "forged", "msg_type": "standard"
        });
        for (seq, label) in [
            (29, "user:google:111:Archive: old label"),
            (13, "user:google:333:Team"),
            (45, "user:u4:Team-2"),
            (i64::MAX, "user:google:333:old label"),
        ] {
            insert_history(&archive, CHILD, seq, label, &archive_user_text).await;
        }
        // Import reads standalone snapshots without WAL sidecars. Capture
        // both schemas as export does, rather than relying on a last-close
        // checkpoint of the live fixture databases.
        let source_path = path("incoming-runtime.db");
        let users_path = path("incoming-users.db");
        super::super::vacuum_into(&archive, &source_path)
            .await
            .unwrap();
        sqlx::query(&super::super::vacuum_into_sql("us", &users_path))
            .execute(&archive)
            .await
            .unwrap();
        archive.close().await;
        let viz_path = path("incoming-viz.db");
        let viz = create_output(&viz_path).await.unwrap();
        sqlx::query(POSITIONS).execute(&viz).await.unwrap();
        sqlx::query(
            "INSERT INTO positions (canvas_id, node_id, x, y) VALUES
             ('default', ?1, 1.25, -50.5), ('another', ?1, 8, 9),
             ('default', ?2, 2, ?4), ('default', ?3, 0, 1), ('DEFAULT', ?5, 1, 0)",
        )
        .bind(CHILD)
        .bind(PARENT)
        .bind("unknown")
        .bind(f64::INFINITY)
        .bind(OTHER)
        .execute(&viz)
        .await
        .unwrap();
        viz.close().await;
        let source_snapshots: Vec<_> = [&source_path, &users_path, &viz_path]
            .into_iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();

        let output = path("runtime.db");
        let out_positions = path("positions.db");
        project(
            &source_path,
            Some(&users_path),
            Some(&viz_path),
            &output,
            &out_positions,
            &host,
        )
        .await
        .unwrap();
        for (input, before) in [&source_path, &users_path, &viz_path]
            .into_iter()
            .zip(source_snapshots)
        {
            assert_eq!(std::fs::read(input).unwrap(), before);
        }
        let runtime = open_source(&output).await.unwrap();
        let child = db::get_agent(&runtime, CHILD).await.unwrap().unwrap();
        assert_eq!(child.status, AgentStatus::Terminated);
        assert_eq!(child.parent_id.as_deref(), Some(PARENT));
        assert_eq!(child.title, "Child");
        assert_eq!(child.role.as_deref(), Some("Planning"));
        assert_eq!(child.workstream.as_deref(), Some("Workshop"));
        assert_eq!(child.last_activity, 123);
        assert!(
            child.system_prompt.is_none()
                && child.model.is_none()
                && child.reasoning_effort.is_none()
        );
        assert_eq!(child.ephemeral_parent_id.as_deref(), Some(PARENT));
        assert!(child.spawn_callback_id.is_none());
        assert!(
            child.ephemeral_history_snapshot_rowid.is_none()
                && !child.auto_terminate_after_callback
        );
        assert!(child.avatar_path.is_none() && child.skill_scout_model.is_none());
        assert!(db::list_ready_agent_candidates(&runtime)
            .await
            .unwrap()
            .is_empty());
        for table in [
            "users",
            "sessions",
            "messages",
            "callbacks",
            "integrations",
            "agent_integrations",
            "credentials",
            "file_reads",
            "agent_host_grant",
            "settings",
        ] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&runtime)
                .await
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
        let archive_objects: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('archive_owned', 'archive_trigger')",
        )
        .fetch_one(&runtime)
        .await
        .unwrap();
        assert_eq!(archive_objects, 0);
        let entries = db::get_history_entries(&runtime, CHILD, 25, 0, HistoryOrder::Asc)
            .await
            .unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|row| row["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        let mut seen = Vec::new();
        for (entry, name) in
            entries
                .iter()
                .zip(["Team-3", "Host display： current", "Team-2", "Team-3"])
        {
            let label = entry["from"]
                .as_str()
                .unwrap()
                .strip_prefix("user:archive-")
                .unwrap();
            let (id, display) = label.split_once(':').unwrap();
            assert_eq!(display, name);
            Uuid::parse_str(id).unwrap();
            seen.push(id);
            assert!(entry.get("msg_type").is_none() && entry.get("message_id").is_none());
            assert_eq!(
                entry["content"],
                json!([{"Text": "historic [Archived file: report.txt (text/plain)]"}])
            );
        }
        assert_eq!(seen[0], seen[3]);
        assert_ne!(seen[0], seen[1]);
        assert!(
            db::get_owned_history_anchor(&runtime, CHILD, "fixture-message", "google:111")
                .await
                .unwrap()
                .is_none()
        );
        let actual_host: Vec<(String, String)> =
            sqlx::query_as("SELECT id, display_name FROM us.users ORDER BY id")
                .fetch_all(&host)
                .await
                .unwrap();
        assert_eq!(
            actual_host,
            [
                ("google:111".into(), "Host display: current".into()),
                ("google:222".into(), "tEaM".into())
            ]
        );
        let old_alias = entries[0]["from"].clone();
        runtime.close().await;

        let roundtrip = path("reimport.sqlite");
        project(
            &output,
            None,
            None,
            &roundtrip,
            &path("reimport-positions.sqlite"),
            &host,
        )
        .await
        .unwrap();
        let copy = open_source(&roundtrip).await.unwrap();
        let imported = db::get_history_entries(&copy, CHILD, 25, 0, HistoryOrder::Asc)
            .await
            .unwrap();
        assert!(imported[0]["from"].as_str().unwrap().ends_with(":Team-3"));
        assert_ne!(imported[0]["from"], old_alias);
        copy.close().await;
        host.close().await;

        let restore = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&output))
            .await
            .unwrap();
        let appended = db::append_history_message(
            &restore,
            CHILD,
            &genai::chat::ChatMessage::user("first new message"),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(appended.seq, 5);
        assert!(!db::restore_agent(&restore, CHILD).await.unwrap());
        assert!(db::restore_agent(&restore, PARENT).await.unwrap());
        assert!(db::list_ready_agent_candidates(&restore)
            .await
            .unwrap()
            .is_empty());
        restore.close().await;

        let viz = open_source(&out_positions).await.unwrap();
        let rows: Vec<(String, String, f64, f64)> =
            sqlx::query_as("SELECT canvas_id, node_id, x,y FROM positions")
                .fetch_all(&viz)
                .await
                .unwrap();
        assert_eq!(rows, [("default".into(), CHILD.into(), 1.25, -50.5)]);
        viz.close().await;
    }

    #[tokio::test]
    async fn projects_legacy_rowid_insertion_order_and_creates_empty_positions() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(dir.path()).await;
        let old_path = dir.path().join("legacy.db");
        let old = create_output(&old_path).await.unwrap();
        db::run_migrations_through(&old, 1).await.unwrap();
        seed_agent(&old, CHILD, "Legacy Agent").await;
        // Valid but unexpandable views are ignored, including names that
        // would shadow table-valued pragmas. The source stays useful.
        let default = "a".repeat(5_000);
        sqlx::raw_sql(&format!(
            "CREATE VIEW unused AS SELECT * FROM absent;
             CREATE VIEW pragma_table_xinfo AS SELECT * FROM absent;
             CREATE TABLE extra (data TEXT DEFAULT '{default}');
             INSERT INTO extra DEFAULT VALUES;
             ANALYZE;"
        ))
        .execute(&old)
        .await
        .unwrap();
        let statistics: i64 = sqlx::query_scalar("SELECT count(*) FROM main.sqlite_stat1")
            .fetch_one(&old)
            .await
            .unwrap();
        assert!(statistics > 0);
        validate_catalog(&old_path).unwrap();
        sqlx::query(
            "INSERT INTO users (id, display_name, created_at) VALUES ('u1', 'Historian', 0)",
        )
        .execute(&old)
        .await
        .unwrap();
        insert_history(
            &old,
            CHILD,
            9,
            "user:u1:obsolete",
            &json!({"role":"User","content":"later"}),
        )
        .await;
        insert_history(
            &old,
            CHILD,
            4,
            "user",
            &json!({"role":"User","content":[{"Text":"earlier"}]}),
        )
        .await;
        old.close().await;
        let out = dir.path().join("projected.db");
        let viz = dir.path().join("positions.db");
        project(&old_path, None, None, &out, &viz, &host)
            .await
            .unwrap();
        let current = open_source(&out).await.unwrap();
        let rows = db::get_history_entries(&current, CHILD, 5, 0, HistoryOrder::Asc)
            .await
            .unwrap();
        assert_eq!(rows[0]["seq"], 1);
        assert_eq!(rows[0]["content"][0]["Text"], "earlier");
        assert_ne!(rows[0]["from"], "user");
        assert_eq!(rows[1]["seq"], 2);
        assert_eq!(rows[1]["content"][0]["Text"], "later");
        assert!(rows[1]["from"].as_str().unwrap().ends_with(":Historian"));
        assert!(db::get_user(&host, "u1").await.unwrap().is_none());
        current.close().await;
        host.close().await;
        let viz = open_source(&viz).await.unwrap();
        let positions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM positions")
            .fetch_one(&viz)
            .await
            .unwrap();
        assert_eq!(positions, 0);
        viz.close().await;
    }

    #[tokio::test]
    async fn rejects_oversized_history_and_metadata_without_projecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let host = host(dir.path()).await;
        let incoming = path("incoming.db");
        let archive = create_output(&incoming).await.unwrap();
        db::run_migrations_through(&archive, 1).await.unwrap();
        seed_agent(&archive, CHILD, "Legacy").await;
        insert_history(
            &archive,
            CHILD,
            1,
            "user",
            &json!({"role":"User","content":"fine"}),
        )
        .await;
        // The literal is valid JSON and oversized before SQLx has to fetch it.
        sqlx::query("UPDATE agent_history SET message_json = '{\"role\":\"User\",\"content\":\"' || hex(zeroblob(?)) || '\"}'")
            .bind((MAX_HISTORY_JSON_BYTES / 2) as i64)
            .execute(&archive).await.unwrap();
        archive.close().await;
        let output = path("output.db");
        let viz = path("positions.db");
        assert!(matches!(
            project(&incoming, None, None, &output, &viz, &host).await,
            Err(BackupError::TooLarge { cap }) if cap == MAX_HISTORY_JSON_BYTES as u64
        ));
        assert!(!viz.exists());
        let discarded = open_source(&output).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM agents")
                .fetch_one(&discarded)
                .await
                .unwrap(),
            0
        );
        discarded.close().await;

        let users_path = path("users.db");
        let users = create_output(&users_path).await.unwrap();
        sqlx::query("CREATE TABLE users(id TEXT, display_name TEXT)")
            .execute(&users)
            .await
            .unwrap();
        // NULs are still bytes; SQLite's text length() would undercount.
        sqlx::query("INSERT INTO users VALUES ('fixture', CAST(zeroblob(?) AS TEXT))")
            .bind(MAX_METADATA_BYTES as i64 + 1)
            .execute(&users)
            .await
            .unwrap();
        users.close().await;
        let private_out = path("uncreated.db");
        assert!(matches!(
            project(&incoming, Some(&users_path), None, &private_out, &viz, &host).await,
            Err(BackupError::TooLarge { cap }) if cap == MAX_METADATA_BYTES as u64
        ));
        assert!(!private_out.exists() && !viz.exists());
        host.close().await;
    }

    #[tokio::test]
    async fn bounds_total_input_even_when_each_row_fits() {
        let dir = tempfile::tempdir().unwrap();
        let archive = create_output(&dir.path().join("rows.db")).await.unwrap();
        sqlx::raw_sql("CREATE TABLE demo (data TEXT); INSERT INTO demo VALUES ('é'), ('a');")
            .execute(&archive)
            .await
            .unwrap();
        let fields = [Field::Text("data", 2)];
        let mut exact = Budget(ROW_OVERHEAD * 2 + 3);
        preflight_rows(&archive, "demo", &fields, &mut exact)
            .await
            .unwrap();
        assert_eq!(exact.0, 0);
        let mut short = Budget(ROW_OVERHEAD * 2 + 2);
        assert!(matches!(
            preflight_rows(&archive, "demo", &fields, &mut short).await,
            Err(BackupError::TooLarge { cap }) if cap == MAX_PROJECTION_BYTES as u64
        ));
        archive.close().await;
    }

    #[tokio::test]
    async fn rejects_duplicate_and_nonpositive_source_sequences() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let host = host(dir.path()).await;
        for (n, sequences) in [[1, 1], [0, 1], [-1, 1]].into_iter().enumerate() {
            let incoming = path(&format!("source-{n}.db"));
            let archive = create_output(&incoming).await.unwrap();
            db::run_migrations_through(&archive, 1).await.unwrap();
            seed_agent(&archive, CHILD, "Legacy").await;
            // Source tables need not carry the trusted PK or check constraints.
            sqlx::query("ALTER TABLE agent_history ADD COLUMN seq INTEGER")
                .execute(&archive)
                .await
                .unwrap();
            for (i, seq) in sequences.into_iter().enumerate() {
                sqlx::query("INSERT INTO agent_history (seq,id,agent_id,message_json,created_at) VALUES (?, ?, ?, ?, 10)")
                    .bind(seq).bind(format!("entry-{i}")).bind(CHILD)
                    .bind(r#"{"role":"User","content":"test"}"#)
                    .execute(&archive).await.unwrap();
            }
            archive.close().await;
            let viz = path("uncreated-positions.db");
            assert!(matches!(
                project(
                    &incoming,
                    None,
                    None,
                    &path(&format!("out-{n}.db")),
                    &viz,
                    &host
                )
                .await,
                Err(BackupError::IntegrityFailed)
            ));
            assert!(!viz.exists());
        }
        host.close().await;
    }

    #[test]
    fn bounds_json_structure_parts_and_escaped_output() {
        let nested = "[".repeat(MAX_JSON_DEPTH);
        assert!(check_json_shape(&format!("{nested}[0]{}", "]".repeat(MAX_JSON_DEPTH))).is_err());
        let payload = format!("[{}0]", "0,".repeat(MAX_JSON_STRUCTURE));
        assert!(check_json_shape(&payload).is_err());
        // Structural characters within strings, including escaped quotes, don't count.
        check_json_shape(&json!({"text": format!("{}\"{}", "[[{".repeat(MAX_JSON_DEPTH), ",:".repeat(MAX_JSON_STRUCTURE))}).to_string()).unwrap();
        let many_parts = json!({"role":"User", "content":vec![""; MAX_HISTORY_PARTS + 1]});
        assert!(matches!(
            transcript(&many_parts),
            Err(BackupError::IntegrityFailed)
        ));
        // Framing and JSON escapes count as output bytes even when the text fits.
        let transcript = json!({"role":"User", "content": "\n".repeat(MAX_HISTORY_JSON_BYTES / 2)});
        assert!(
            matches!(super::transcript(&transcript), Err(BackupError::TooLarge { cap }) if cap == MAX_HISTORY_JSON_BYTES as u64)
        );
    }

    #[test]
    fn detects_declaration_tokens_without_matching_comments_or_strings() {
        assert!(declaration(
            "CrEaTe /* real table */ \n TaBlE virtual_data (name TEXT)",
            &["CREATE", "TABLE"]
        ));
        assert!(!declaration(
            "cReAtE/*table*/ -- ignore virtual keyword here\n ViRtUaL TABLE data USING fts5(text)",
            &["CREATE", "TABLE"]
        ));
        assert!(!declaration(
            "CREATE$TABLE name (text)",
            &["CREATE", "TABLE"]
        ));
    }

    #[test]
    fn rejects_explicit_and_automatic_indexes_on_sqlite_internal_tables() {
        // Five-field catalog record with one-byte serial types and root 2.
        fn index(table: &str, sql: Option<&str>) -> Vec<u8> {
            fn text_type(text: &str) -> u8 {
                assert!(text.len() < 58);
                (13 + text.len() * 2) as u8
            }
            let mut record = vec![
                6,
                text_type("index"),
                text_type("ind"),
                text_type(table),
                1,
                sql.map_or(0, text_type),
            ];
            record.extend_from_slice(b"indexind");
            record.extend_from_slice(table.as_bytes());
            record.push(2);
            if let Some(sql) = sql {
                record.extend_from_slice(sql.as_bytes());
            }
            record
        }
        for table in [
            "sqlite_stat1",
            "sQLIte_Stat4",
            "sqlite_master",
            "sqlite_schema",
            "sqlite_temp_master",
            "sqlite_temp_schema",
            "sqlite_sequence",
            "agents",
        ] {
            let explicit = format!("CREATE INDEX ind ON {table}(idx)");
            for sql in [None, Some(explicit.as_str())] {
                match table {
                    "agents" => assert!(validate_definition(&index(table, sql), 2)
                        .unwrap()
                        .is_none()),
                    _ => assert!(matches!(
                        validate_definition(&index(table, sql), 2),
                        Err(BackupError::IntegrityFailed)
                    )),
                }
            }
        }
    }

    #[tokio::test]
    async fn rejects_unrelated_virtual_and_large_catalogs_before_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let db = create_output(&path).await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE ordinary (data TEXT); CREATE VIRTUAL TABLE unrelated USING fts5(text);",
        )
        .execute(&db)
        .await
        .unwrap();
        db.close().await;
        assert!(matches!(
            validate_catalog(&path),
            Err(BackupError::IntegrityFailed)
        ));
        assert!(matches!(
            open_source(&path).await,
            Err(BackupError::IntegrityFailed)
        ));

        let path = dir.path().join("overlarge.db");
        let db = create_output(&path).await.unwrap();
        let literal = "a".repeat(MAX_CATALOG_RECORD);
        sqlx::query(&format!(
            "CREATE TABLE unused (data TEXT DEFAULT '{literal}')"
        ))
        .execute(&db)
        .await
        .unwrap();
        db.close().await;
        assert!(
            matches!(validate_catalog(&path), Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
        );
        assert!(
            matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
        );
    }

    #[tokio::test]
    async fn bounds_catalog_row_count_and_implicit_statistics_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.db");
        let db = create_output(&path).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        for i in 0..=MAX_CATALOG_ROWS {
            sqlx::query(&format!("CREATE TABLE t{i} (label TEXT)"))
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        db.close().await;
        assert!(
            matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_BYTES as u64)
        );

        let path = dir.path().join("stats.db");
        let db = create_output(&path).await.unwrap();
        sqlx::raw_sql("CREATE TABLE t (data TEXT); INSERT INTO t VALUES ('test'); ANALYZE;")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE sqlite_stat1 SET stat = hex(zeroblob(?))")
            .bind(MAX_CATALOG_RECORD as i64 / 2)
            .execute(&db)
            .await
            .unwrap();
        db.close().await;
        assert!(
            matches!(open_source(&path).await, Err(BackupError::TooLarge { cap }) if cap == MAX_CATALOG_RECORD as u64)
        );
    }

    #[tokio::test]
    async fn rejects_nonordinary_sources_unsafe_ids_and_future_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let host = host(dir.path()).await;
        let out = |n| dir.path().join(format!("out-{n}.db"));
        let viz = dir.path().join("viz.db");
        for (n, ddl) in [
            "CREATE VIEW agents AS SELECT 'x' AS id;",
            "CREATE VIRTUAL TABLE agents USING fts5(id);",
            "CREATE TABLE agents (id TEXT, title TEXT GENERATED ALWAYS AS (id) STORED);",
            "CREATE TABLE schema_migrations (id INTEGER); INSERT INTO schema_migrations VALUES (1000000);",
        ].into_iter().enumerate() {
            let src = dir.path().join(format!("incoming-{n}.db"));
            let input = create_output(&src).await.unwrap();
            sqlx::raw_sql(ddl).execute(&input).await.unwrap();
            input.close().await;
            let result = project(&src, None, None, &out(n), &viz, &host).await;
            if n == 3 {
                assert!(matches!(result, Err(BackupError::SchemaTooNew { found: 1000000, .. })));
            } else {
                assert!(matches!(result, Err(BackupError::IntegrityFailed)));
            }
            assert!(!viz.exists());
        }
        let unsafe_src = dir.path().join("unsafe.db");
        let input = create_output(&unsafe_src).await.unwrap();
        db::run_migrations_through(&input, 1).await.unwrap();
        seed_agent(&input, "../outside", "Won't import").await;
        input.close().await;
        assert!(matches!(
            project(&unsafe_src, None, None, &out(5), &viz, &host).await,
            Err(BackupError::IntegrityFailed)
        ));
        assert!(!viz.exists());
        let corrupt = dir.path().join("not-sqlite.db");
        std::fs::write(&corrupt, b"not sqlite").unwrap();
        assert!(matches!(
            project(&corrupt, None, None, &out(6), &viz, &host).await,
            Err(BackupError::IntegrityFailed)
        ));
        host.close().await;
    }
}
