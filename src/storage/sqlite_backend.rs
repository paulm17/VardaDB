use byteorder::{BigEndian, ByteOrder};
use lru::LruCache;
use rusqlite::ffi::{sqlite3_auto_extension, sqlite3_reset_auto_extension};
use rusqlite::OptionalExtension;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tracing::{error, info};

/// Default dimensionality of the `vec_data` embedding column.
pub const DEFAULT_VECTOR_DIMS: usize = 1024;

/// Process-wide override for the vector dimensionality (set from `VardaConfig`).
static CONFIGURED_VECTOR_DIMS: AtomicUsize = AtomicUsize::new(0);

/// Set the vector dimensionality used when creating new `vec_data` tables.
/// Called by `init_system` from `[search] vector_dims` in `VardaConfig`.
pub fn set_configured_vector_dims(dims: usize) {
    CONFIGURED_VECTOR_DIMS.store(dims.max(1), Ordering::SeqCst);
}

/// The explicitly configured dims, if any (config value takes priority over env).
pub fn configured_vector_dims() -> Option<usize> {
    match CONFIGURED_VECTOR_DIMS.load(Ordering::SeqCst) {
        0 => None,
        n => Some(n),
    }
}

/// Effective dims for newly created `vec_data` tables:
/// config override > `VARDADB_VECTOR_DIMS` env var > [`DEFAULT_VECTOR_DIMS`].
pub fn effective_vector_dims() -> usize {
    configured_vector_dims()
        .or_else(|| {
            std::env::var("VARDADB_VECTOR_DIMS")
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|d| *d > 0)
        })
        .unwrap_or(DEFAULT_VECTOR_DIMS)
}

/// Extract the embedding dimensionality from a `CREATE VIRTUAL TABLE ... USING vec0(...)`
/// DDL string by locating the `float[N]` column type.
fn parse_vec_dims_from_ddl(ddl: &str) -> Option<usize> {
    let marker = "float[";
    let start = ddl.to_ascii_lowercase().find(marker)? + marker.len();
    let rest = &ddl[start..];
    let end = rest.find(']')?;
    rest[..end].trim().parse::<usize>().ok().filter(|d| *d > 0)
}

macro_rules! dbg_info {
    ($($arg:tt)*) => {
        if crate::debug_logging() {
            info!($($arg)*);
        }
    };
}

/// Low-level SQLite backend — manages connections and table lifecycle.
/// Replaces `fjall::Database`.
pub struct SqliteBackend {
    /// Single writer connection (WAL mode allows only one writer at a time anyway)
    writer: Mutex<Connection>,
    /// Pool of reader connections for concurrent GraphQL queries
    reader_pool: Mutex<Vec<Connection>>,
    /// Path to the database file (for creating new reader connections)
    path: PathBuf,
    /// Effective dimensionality of this backend's `vec_data` table
    /// (0 until `create_native_search_tables` has run).
    vector_dims: AtomicUsize,
    /// Main tables whose resumable type-index migration is currently running.
    node_type_migrations_running: Mutex<HashSet<String>>,
    /// Last worker error, retained so typed-search callers receive the cause
    /// instead of an indistinguishable empty result.
    node_type_migration_errors: Mutex<HashMap<String, String>>,
    /// Whether the candidate-bounded FTS side-index worker is running.
    fts_scope_migration_running: Mutex<bool>,
    /// Last candidate-bounded FTS side-index worker error.
    fts_scope_migration_error: Mutex<Option<String>>,
}

impl SqliteBackend {
    /// Open (or create) a SQLite database at the exact given path.
    /// Runs performance PRAGMAs on the connection.
    pub fn new(db_path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        dbg_info!(db_path = %db_path.display(), "SqliteBackend: opening database");

        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
            dbg_info!(parent = %parent.display(), "SqliteBackend: ensured parent directory exists");
        }

        // Register sqlite-vec extension exactly once (sqlite3_auto_extension is
        // cumulative — calling it N times registers the init function N times,
        // causing each new connection to run it N times → SIGTRAP with ≥3 DBs).
        static SQLITE_VEC_INIT: std::sync::Once = std::sync::Once::new();
        SQLITE_VEC_INIT.call_once(|| unsafe {
            sqlite3_reset_auto_extension();
            sqlite3_auto_extension(Some(std::mem::transmute(
                sqlite_vec::sqlite3_vec_init as *const (),
            )));
        });

        let writer = Connection::open(&db_path)?;
        dbg_info!(db_path = %db_path.display(), "SqliteBackend: writer connection opened");
        Self::apply_pragmas(&writer)?;
        dbg_info!(db_path = %db_path.display(), "SqliteBackend: pragmas applied to writer connection");

        Ok(Self {
            writer: Mutex::new(writer),
            reader_pool: Mutex::new(Vec::new()),
            path: db_path,
            vector_dims: AtomicUsize::new(0),
            node_type_migrations_running: Mutex::new(HashSet::new()),
            node_type_migration_errors: Mutex::new(HashMap::new()),
            fts_scope_migration_running: Mutex::new(false),
            fts_scope_migration_error: Mutex::new(None),
        })
    }

    /// Apply performance PRAGMAs to a connection.
    fn apply_pragmas(conn: &Connection) -> anyhow::Result<()> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA mmap_size = 30000000000;
             PRAGMA cache_size = -65536;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;",
        )?;
        Ok(())
    }

    /// Create a standard KV table (key BLOB PRIMARY KEY, value BLOB).
    pub fn create_table(&self, name: &str) -> anyhow::Result<()> {
        dbg_info!(db_path = %self.path.display(), table = %name, "SqliteBackend: creating table if needed");
        let conn = self.writer.lock().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS \"{}\" (key BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;",
            name
        ))?;
        dbg_info!(db_path = %self.path.display(), table = %name, "SqliteBackend: create_table complete");
        Ok(())
    }

    /// Create Full-Text Search and Vector tables for native search.
    ///
    /// The `vec_data` dimensionality comes from the process-wide configuration
    /// (`set_configured_vector_dims` / `VARDADB_VECTOR_DIMS`), defaulting to
    /// [`DEFAULT_VECTOR_DIMS`]. If a `vec_data` table already exists (created with
    /// different dims), the existing schema wins — its dims are introspected and
    /// reported via [`SqliteBackend::vector_dims`] so writers validate against it.
    pub fn create_native_search_tables(&self) -> anyhow::Result<()> {
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: creating native search tables if needed");
        let conn = self.writer.lock().unwrap();
        // FTS tables are created unconditionally (idempotent); only vec_data
        // creation is gated on the dims probe so an existing table's schema
        // always wins.
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS fts_data USING fts5(uid UNINDEXED, field UNINDEXED, text_content, tokenize='porter unicode61');
             CREATE VIRTUAL TABLE IF NOT EXISTS fts_term_data USING fts5(uid UNINDEXED, field UNINDEXED, text_content, tokenize='unicode61');
             CREATE VIRTUAL TABLE IF NOT EXISTS fts_trigram_data USING fts5(uid UNINDEXED, field UNINDEXED, text_content, tokenize='trigram');
             CREATE VIRTUAL TABLE IF NOT EXISTS fts_scope_data USING fts5(uid, field UNINDEXED, text_content, tokenize='porter unicode61');
             CREATE VIRTUAL TABLE IF NOT EXISTS fts_scope_term_data USING fts5(uid, field UNINDEXED, text_content, tokenize='unicode61');
             CREATE VIRTUAL TABLE IF NOT EXISTS fts_scope_trigram_data USING fts5(uid, field UNINDEXED, text_content, tokenize='trigram');
             CREATE TABLE IF NOT EXISTS fts_scope_index_migrations (
                 source_table TEXT PRIMARY KEY,
                 cursor INTEGER,
                 complete INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS node_types (uid INTEGER PRIMARY KEY, type_name TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS node_types_type_uid ON node_types(type_name, uid);
             CREATE TABLE IF NOT EXISTS node_type_index_migrations (
                 main_table TEXT PRIMARY KEY,
                 cursor BLOB,
                 complete INTEGER NOT NULL DEFAULT 0
             );",
        )?;
        let effective_dims = if let Some(existing) = Self::existing_vec_dims(&conn)? {
            existing
        } else {
            let dims = effective_vector_dims();
            conn.execute_batch(&format!(
                "CREATE VIRTUAL TABLE IF NOT EXISTS vec_data USING vec0(uid INTEGER PRIMARY KEY, embedding float[{dims}]);"
            ))?;
            dims
        };
        self.vector_dims
            .store(effective_dims, Ordering::Release);
        dbg_info!(
            db_path = %self.path.display(),
            vector_dims = effective_dims,
            "SqliteBackend: native search table setup complete"
        );
        Ok(())
    }

    /// Source and candidate-bounded FTS tables. The scoped tables index UID
    /// as a real FTS column, so MATCH can intersect the candidate UID terms
    /// before ranking instead of scanning every corpus hit and applying an
    /// unindexed `uid IN (...)` post-filter.
    pub(crate) fn fts_scope_tables() -> [(&'static str, &'static str); 3] {
        [
            ("fts_data", "fts_scope_data"),
            ("fts_term_data", "fts_scope_term_data"),
            ("fts_trigram_data", "fts_scope_trigram_data"),
        ]
    }

    /// Start the resumable copy of legacy FTS rows into the UID-indexed
    /// scoped tables. Marker creation is O(1); all source scanning happens on
    /// the worker, keeping Storage::new/attach/rebind responsive.
    pub fn start_fts_scope_index_migration(
        self: &std::sync::Arc<Self>,
    ) -> anyhow::Result<()> {
        self.with_writer(|conn| {
            for (source, _) in Self::fts_scope_tables() {
                conn.execute(
                    "INSERT OR IGNORE INTO fts_scope_index_migrations(source_table, cursor, complete) VALUES (?1, NULL, 0)",
                    params![source],
                )?;
            }
            Ok(())
        })?;

        let complete = {
            let conn = self.get_reader()?;
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM fts_scope_index_migrations WHERE complete = 1",
                [],
                |row| row.get(0),
            )?;
            self.return_reader(conn);
            count == Self::fts_scope_tables().len() as i64
        };
        if complete {
            return Ok(());
        }

        {
            let mut running = self.fts_scope_migration_running.lock().unwrap();
            if *running {
                return Ok(());
            }
            *running = true;
            *self.fts_scope_migration_error.lock().unwrap() = None;
        }

        let backend = std::sync::Arc::clone(self);
        std::thread::Builder::new()
            .name("vardadb-fts-scope-index".to_string())
            .spawn(move || {
                let result = backend.run_fts_scope_index_migration();
                if let Err(error) = result {
                    *backend.fts_scope_migration_error.lock().unwrap() = Some(error.to_string());
                    error!(
                        db_path = %backend.path.display(),
                        error = %error,
                        "SqliteBackend: candidate-bounded FTS migration failed"
                    );
                }
                *backend.fts_scope_migration_running.lock().unwrap() = false;
            })?;
        Ok(())
    }

    /// Wait for the durable scoped FTS markers. Queries never fall back to
    /// the legacy unbounded scan while this migration is incomplete.
    pub fn wait_for_fts_scope_index(&self) -> anyhow::Result<()> {
        let started = std::time::Instant::now();
        let mut reported = false;
        loop {
            let complete = {
                let conn = self.get_reader()?;
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM fts_scope_index_migrations WHERE complete = 1",
                    [],
                    |row| row.get(0),
                )?;
                self.return_reader(conn);
                count == Self::fts_scope_tables().len() as i64
            };
            if complete {
                if reported {
                    dbg_info!(
                        db_path = %self.path.display(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "SqliteBackend: candidate-bounded FTS migration complete"
                    );
                }
                return Ok(());
            }
            if !*self.fts_scope_migration_running.lock().unwrap() {
                if let Some(error) = self.fts_scope_migration_error.lock().unwrap().clone() {
                    return Err(anyhow::anyhow!(
                        "candidate-bounded FTS migration failed: {error}"
                    ));
                }
                return Err(anyhow::anyhow!(
                    "candidate-bounded FTS migration is not running"
                ));
            }
            if !reported && started.elapsed().as_secs() >= 1 {
                reported = true;
                dbg_info!(
                    db_path = %self.path.display(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "SqliteBackend: waiting for candidate-bounded FTS migration"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn run_fts_scope_index_migration(&self) -> anyhow::Result<()> {
        const BATCH_SIZE: i64 = 2048;
        let started = std::time::Instant::now();
        let mut copied = 0u64;
        for (source, target) in Self::fts_scope_tables() {
            let mut cursor: Option<i64> = {
                let conn = self.get_reader()?;
                let value = conn
                    .query_row(
                        "SELECT cursor FROM fts_scope_index_migrations WHERE source_table = ?1",
                        params![source],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .optional()?;
                self.return_reader(conn);
                value.flatten()
            };
            loop {
                let rows: Vec<(i64, i64, String, String)> = {
                    let conn = self.get_reader()?;
                    let rows = if let Some(cursor) = cursor {
                        let sql = format!(
                            "SELECT rowid, uid, field, text_content FROM {source} WHERE rowid > ?1 ORDER BY rowid LIMIT {BATCH_SIZE}"
                        );
                        conn.prepare(&sql)?
                            .query_map(params![cursor], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                            })?
                            .collect::<Result<Vec<_>, _>>()?
                    } else {
                        let sql = format!(
                            "SELECT rowid, uid, field, text_content FROM {source} ORDER BY rowid LIMIT {BATCH_SIZE}"
                        );
                        conn.prepare(&sql)?
                            .query_map([], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                            })?
                            .collect::<Result<Vec<_>, _>>()?
                    };
                    self.return_reader(conn);
                    rows
                };
                if rows.is_empty() {
                    self.write_batch(|conn| {
                        conn.execute(
                            "UPDATE fts_scope_index_migrations SET complete = 1 WHERE source_table = ?1",
                            params![source],
                        )?;
                        Ok(())
                    })?;
                    break;
                }
                let last_rowid = rows.last().expect("non-empty migration batch").0;
                self.write_batch(|conn| {
                    let sql = format!(
                        "SELECT uid, field, text_content FROM {source} WHERE rowid = ?1"
                    );
                    let insert_sql = format!(
                        "INSERT OR REPLACE INTO {target}(rowid, uid, field, text_content) VALUES (?1, ?2, ?3, ?4)"
                    );
                    for (rowid, _, _, _) in &rows {
                        // Re-read the source row inside the writer transaction.
                        // A concurrent update/delete therefore cannot resurrect
                        // stale text in the scoped index.
                        let current = conn
                            .query_row(&sql, params![rowid], |row| {
                                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
                            })
                            .optional()?;
                        let Some((current_uid, current_field, current_text)) = current else {
                            continue;
                        };
                        conn.execute(
                            &insert_sql,
                            params![rowid, format!("u{}", current_uid as u64), current_field, current_text],
                        )?;
                    }
                    conn.execute(
                        "UPDATE fts_scope_index_migrations SET cursor = ?1 WHERE source_table = ?2 AND complete = 0",
                        params![last_rowid, source],
                    )?;
                    Ok(())
                })?;
                copied += rows.len() as u64;
                cursor = Some(last_rowid);
                if copied % 100_000 < BATCH_SIZE as u64 {
                    dbg_info!(
                        db_path = %self.path.display(),
                        source_table = source,
                        rows = copied,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "SqliteBackend: candidate-bounded FTS migration progress"
                    );
                }
            }
        }
        dbg_info!(
            db_path = %self.path.display(),
            rows = copied,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "SqliteBackend: candidate-bounded FTS migration complete"
        );
        Ok(())
    }

    /// Start the pre-existing-data type side-index migration in the background.
    ///
    /// The migration is resumable: every batch commits its source-key cursor
    /// and index rows in one transaction. Normal mutations maintain
    /// `node_types` atomically, so newly opened databases remain searchable as
    /// soon as this background work completes without blocking startup.
    pub fn start_node_type_index_migration(
        self: &std::sync::Arc<Self>,
        main_table: &str,
    ) -> anyhow::Result<()> {
        if !self.prepare_node_type_migration(main_table)? {
            return Ok(());
        }

        let table = main_table.to_string();
        {
            let mut running = self.node_type_migrations_running.lock().unwrap();
            if !running.insert(table.clone()) {
                return Ok(());
            }
            self.node_type_migration_errors
                .lock()
                .unwrap()
                .remove(&table);
        }

        let backend = std::sync::Arc::clone(self);
        let spawn_result = std::thread::Builder::new()
            .name(format!("vardadb-type-index-{}", table))
            .spawn(move || {
                let result = backend.run_node_type_index_migration(&table);
                if let Err(error) = result {
                    backend
                        .node_type_migration_errors
                        .lock()
                        .unwrap()
                        .insert(table.clone(), error.to_string());
                    error!(
                        db_path = %backend.path.display(),
                        main_table = %table,
                        error = %error,
                        "SqliteBackend: type-index migration failed"
                    );
                }
                backend
                    .node_type_migrations_running
                    .lock()
                    .unwrap()
                    .remove(&table);
            });
        if let Err(error) = spawn_result {
            self.node_type_migrations_running
                .lock()
                .unwrap()
                .remove(main_table);
            self.node_type_migration_errors
                .lock()
                .unwrap()
                .insert(main_table.to_string(), error.to_string());
            return Err(error.into());
        }
        Ok(())
    }

    /// Compatibility entry point for callers that explicitly request a
    /// synchronous rebuild. Startup paths use the background method above.
    pub fn rebuild_node_type_index(&self, main_table: &str) -> anyhow::Result<()> {
        self.prepare_node_type_migration(main_table)?;
        self.run_node_type_index_migration(main_table)
    }

    /// Wait until the durable migration marker says typed FTS joins are safe.
    /// This is intentionally an explicit wait rather than a partial-result
    /// fallback: a query arriving during migration must never silently omit
    /// matching rows or trigger an unbounded FTS scan.
    pub fn wait_for_node_type_index(&self, main_table: &str) -> anyhow::Result<()> {
        let start = std::time::Instant::now();
        let mut reported = false;
        loop {
            let complete = {
                let conn = self.get_reader()?;
                let result: Option<i64> = conn
                    .query_row(
                        "SELECT complete FROM node_type_index_migrations WHERE main_table = ?1",
                        params![main_table],
                        |row| row.get(0),
                    )
                    .optional()?;
                self.return_reader(conn);
                result == Some(1)
            };
            if complete {
                if reported {
                    dbg_info!(
                        db_path = %self.path.display(),
                        main_table,
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "SqliteBackend: typed search unblocked after type-index migration"
                    );
                }
                return Ok(());
            }
            if !self
                .node_type_migrations_running
                .lock()
                .unwrap()
                .contains(main_table)
            {
                if let Some(error) = self
                    .node_type_migration_errors
                    .lock()
                    .unwrap()
                    .get(main_table)
                    .cloned()
                {
                    return Err(anyhow::anyhow!(
                        "type-index migration for {main_table} failed: {error}"
                    ));
                }
                return Err(anyhow::anyhow!(
                    "type-index migration for {main_table} is not running"
                ));
            }
            if !reported && start.elapsed().as_secs() >= 1 {
                reported = true;
                dbg_info!(
                    db_path = %self.path.display(),
                    main_table,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "SqliteBackend: typed search waiting for resumable type-index migration"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn prepare_node_type_migration(&self, main_table: &str) -> anyhow::Result<bool> {
        let conn = self.get_reader()?;
        let state: Option<(Option<Vec<u8>>, i64)> = conn
            .query_row(
                "SELECT cursor, complete FROM node_type_index_migrations WHERE main_table = ?1",
                params![main_table],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        self.return_reader(conn);

        if let Some((_, complete)) = state {
            if complete != 1 {
                return Ok(true);
            }
            return Ok(false);
        }

        // Do not inspect legacy rows on the caller path. The worker performs
        // all source scanning and persists completion after it reaches EOF.
        // This keeps first open of a multi-million-row unmarked database O(1).
        self.with_writer(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO node_type_index_migrations(main_table, cursor, complete) VALUES (?1, NULL, 0)",
                params![main_table],
            )?;
            Ok(())
        })?;
        Ok(true)
    }

    fn run_node_type_index_migration(&self, main_table: &str) -> anyhow::Result<()> {
        const BATCH_SIZE: i64 = 1024;
        let started = std::time::Instant::now();
        let mut cursor = self.migration_cursor(main_table)?;
        let mut processed = 0u64;

        loop {
            let keys = {
                let conn = self.get_reader()?;
                let sql = if cursor.is_some() {
                    format!("SELECT key FROM \"{main_table}\" WHERE key > ?1 AND key >= X'03' AND key < X'04' ORDER BY key LIMIT {BATCH_SIZE}")
                } else {
                    format!("SELECT key FROM \"{main_table}\" WHERE key >= X'03' AND key < X'04' ORDER BY key LIMIT {BATCH_SIZE}")
                };
                let mut stmt = conn.prepare(&sql)?;
                let rows = if let Some(ref key) = cursor {
                    stmt.query_map(params![key], |row| row.get::<_, Vec<u8>>(0))?
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?
                        .collect::<Result<Vec<_>, _>>()?
                };
                drop(stmt);
                self.return_reader(conn);
                rows
            };

            if keys.is_empty() {
                self.write_batch(|conn| {
                    conn.execute(
                        "UPDATE node_type_index_migrations SET complete = 1 WHERE main_table = ?1",
                        params![main_table],
                    )?;
                    Ok(())
                })?;
                dbg_info!(
                    db_path = %self.path.display(),
                    main_table,
                    rows = processed,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "SqliteBackend: type-index migration complete"
                );
                return Ok(());
            }

            let last_key = keys.last().cloned().unwrap();
            self.write_batch(|conn| {
                let insert_sql = format!(
                    "INSERT OR REPLACE INTO node_types(uid, type_name) SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM \"{main_table}\" WHERE key = ?3)"
                );
                for key in &keys {
                    let Some(separator) = key[1..].iter().position(|byte| *byte == 0) else {
                        continue;
                    };
                    if key.len() < separator + 10 {
                        continue;
                    }
                    let Ok(type_name) = std::str::from_utf8(&key[1..separator + 1]) else {
                        continue;
                    };
                    let uid = BigEndian::read_u64(&key[key.len() - 8..]);
                    conn.execute(&insert_sql, params![uid as i64, type_name, key])?;
                }
                conn.execute(
                    "UPDATE node_type_index_migrations SET cursor = ?1 WHERE main_table = ?2 AND complete = 0",
                    params![last_key, main_table],
                )?;
                Ok(())
            })?;
            processed += keys.len() as u64;
            cursor = Some(last_key);
            if processed % 100_000 < BATCH_SIZE as u64 {
                dbg_info!(
                    db_path = %self.path.display(),
                    main_table,
                    rows = processed,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "SqliteBackend: type-index migration progress"
                );
            }
        }
    }

    fn migration_cursor(&self, main_table: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let conn = self.get_reader()?;
        let cursor = conn
            .query_row(
                "SELECT cursor FROM node_type_index_migrations WHERE main_table = ?1",
                params![main_table],
                |row| row.get(0),
            )
            .optional()?;
        self.return_reader(conn);
        Ok(cursor.flatten())
    }

    /// Introspect the dimensionality of an already-existing `vec_data` table.
    fn existing_vec_dims(conn: &Connection) -> anyhow::Result<Option<usize>> {
        let ddl: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'vec_data'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(ddl.and_then(|s| parse_vec_dims_from_ddl(&s)))
    }

    /// Effective dimensionality of this backend's `vec_data` table.
    /// Returns [`DEFAULT_VECTOR_DIMS`] before `create_native_search_tables` has run.
    pub fn vector_dims(&self) -> usize {
        match self.vector_dims.load(Ordering::Acquire) {
            0 => effective_vector_dims(),
            n => n,
        }
    }

    /// Create a main data table with an extra `ts` column for LWW.
    pub fn create_main_table(&self, name: &str) -> anyhow::Result<()> {
        dbg_info!(db_path = %self.path.display(), table = %name, "SqliteBackend: creating main table if needed");
        let conn = self.writer.lock().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS \"{}\" (key BLOB PRIMARY KEY, value BLOB NOT NULL, ts BLOB NOT NULL) WITHOUT ROWID;",
            name
        ))?;
        dbg_info!(db_path = %self.path.display(), table = %name, "SqliteBackend: create_main_table complete");
        Ok(())
    }

    /// Drop a table.
    pub fn drop_table(&self, name: &str) -> anyhow::Result<()> {
        let conn = self.writer.lock().unwrap();
        conn.execute_batch(&format!("DROP TABLE IF EXISTS \"{}\";", name))?;
        Ok(())
    }

    /// List all table names from sqlite_master.
    pub fn list_tables(&self) -> Vec<String> {
        let conn = self.writer.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Get a reader connection from the pool (or create a new one).
    pub fn get_reader(&self) -> anyhow::Result<Connection> {
        let start = std::time::Instant::now();
        {
            let mut pool = self.reader_pool.lock().unwrap();
            if let Some(conn) = pool.pop() {
                let elapsed = start.elapsed();
                if elapsed.as_millis() > 5 && crate::debug_logging() {
                    eprintln!(
                        "[STORAGE] get_reader (pool hit) path={} elapsed_ms={}",
                        self.path.display(),
                        elapsed.as_millis()
                    );
                }
                return Ok(conn);
            }
        }
        // Create new reader connection. Auto-extension is already registered globally by `new`
        // but it doesn't hurt to ensure it or just let the connection open.
        // Actually sqlite3_auto_extension applies to all subsequent db connections.
        let conn = Connection::open(&self.path)?;
        Self::apply_pragmas(&conn)?;
        let elapsed = start.elapsed();
        if elapsed.as_millis() > 5 && crate::debug_logging() {
            eprintln!(
                "[STORAGE] get_reader (new conn) path={} elapsed_ms={}",
                self.path.display(),
                elapsed.as_millis()
            );
        }
        Ok(conn)
    }

    /// Return a reader connection to the pool.
    pub fn return_reader(&self, conn: Connection) {
        let mut pool = self.reader_pool.lock().unwrap();
        if pool.len() < 8 {
            pool.push(conn);
        } else {
            dbg_info!(
                db_path = %self.path.display(),
                pool_size = pool.len(),
                "SqliteBackend: dropping excess reader connection"
            );
        }
        // Drop excess connections
    }

    /// Execute a write operation with the writer connection.
    /// The closure receives a reference to the locked writer connection.
    pub fn with_writer<F, R>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&Connection) -> anyhow::Result<R>,
    {
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: acquiring writer lock");
        let conn = self.writer.lock().unwrap();
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: writer lock acquired");
        let result = f(&conn);
        match &result {
            Ok(_) => {
                dbg_info!(db_path = %self.path.display(), "SqliteBackend: writer operation complete")
            }
            Err(e) => {
                error!(db_path = %self.path.display(), error = %e, "SqliteBackend: writer operation failed")
            }
        }
        result
    }

    /// Execute a batch of writes in a single transaction.
    pub fn write_batch<F>(&self, f: F) -> anyhow::Result<()>
    where
        F: FnOnce(&Connection) -> anyhow::Result<()>,
    {
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: starting write batch");
        let conn = self.writer.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        f(&tx)?;
        tx.commit()?;
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: write batch committed");
        Ok(())
    }

    /// Checkpoint the WAL file and merge it into the main database.
    /// Call this on shutdown for a clean exit.
    pub fn shutdown(&self) -> anyhow::Result<()> {
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: running WAL checkpoint for shutdown");
        let conn = self.writer.lock().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        dbg_info!(db_path = %self.path.display(), "SqliteBackend: shutdown checkpoint complete");
        Ok(())
    }
}

impl Drop for SqliteBackend {
    fn drop(&mut self) {
        if let Ok(conn) = self.writer.lock() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

// ─────────────────── SqliteTable ───────────────────

use std::sync::Arc;

/// Cache key for filter_by_field_value results.
#[derive(Clone, Hash, Eq, PartialEq)]
struct FilterCacheKey {
    type_name: String,
    field_name: String,
    op: String,
    target: String,
}

impl FilterCacheKey {
    fn new(type_name: &str, field_name: &str, op: &str, target: &rusqlite::types::Value) -> Self {
        Self {
            type_name: type_name.to_string(),
            field_name: field_name.to_string(),
            op: op.to_string(),
            target: format!("{:?}", target),
        }
    }
}

/// A handle to a named table in the SQLite database.
/// Logical equivalent of `fjall::Keyspace`.
/// Clone is cheap (just Arc + String).
#[derive(Clone)]
pub struct SqliteTable {
    pub name: String,
    backend: Arc<SqliteBackend>,
    /// If true, this table has a `ts` column (main tables).
    has_ts: bool,
    insert_sql: String,
    upsert_lww_sql: String,
    /// LRU cache for filter_by_field_value results (1024 entries max)
    filter_cache: Arc<Mutex<LruCache<FilterCacheKey, Vec<u64>>>>,
}

impl SqliteTable {
    pub fn new(name: String, backend: Arc<SqliteBackend>) -> Self {
        let insert_sql = format!(
        "INSERT INTO \"{}\" (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        name
    );
        let upsert_lww_sql = String::new(); // History tables don't use upsert_lww
        Self {
            name,
            backend,
            has_ts: false,
            insert_sql,
            upsert_lww_sql,
            filter_cache: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap()))),
        }
    }

    /// Create a handle for a main table (has a `ts` column).
    pub fn new_main(name: String, backend: Arc<SqliteBackend>) -> Self {
        let insert_sql = format!(
        "INSERT INTO \"{}\" (key, value, ts) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts",
        name
    );
        let upsert_lww_sql = format!(
            "INSERT INTO \"{}\" (key, value, ts) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts \
         WHERE excluded.ts > \"{}\".ts",
            name, name
        );
        Self {
            name,
            backend,
            has_ts: true,
            insert_sql,
            upsert_lww_sql,
            filter_cache: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap()))),
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }

    // ── Reads (use reader pool) ──

    pub fn get(&self, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        let conn = self.backend.get_reader()?;
        let sql = format!("SELECT value FROM \"{}\" WHERE key = ?1", self.name);
        let result = conn.prepare_cached(&sql).and_then(|mut stmt| {
            stmt.query_row(params![key], |row| row.get::<_, Vec<u8>>(0))
                .optional()
        });
        self.backend.return_reader(conn);
        if let Err(e) = &result {
            error!(table = %self.name, error = %e, "SqliteTable: get failed");
        }
        Ok(result?)
    }

    pub fn contains_key(&self, key: &[u8]) -> anyhow::Result<bool> {
        let conn = self.backend.get_reader()?;
        let sql = format!("SELECT 1 FROM \"{}\" WHERE key = ?1 LIMIT 1", self.name);
        let exists = conn
            .prepare_cached(&sql)
            .and_then(|mut stmt| stmt.query_row(params![key], |_| Ok(())).optional());
        self.backend.return_reader(conn);
        Ok(exists?.is_some())
    }

    /// Prefix scan: returns all (key, value) pairs where key starts with `prefix`.
    /// Results are ordered by key.
    pub fn prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let start = std::time::Instant::now();
        let upper = compute_prefix_upper_bound(prefix);
        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(e) => {
                error!(table = %self.name, error = %e, "SqliteTable: prefix scan failed to get reader");
                return vec![];
            }
        };
        let result = if let Some(ref upper) = upper {
            let sql = format!(
                "SELECT key, value FROM \"{}\" WHERE key >= ?1 AND key < ?2 ORDER BY key",
                self.name
            );
            match conn.prepare_cached(&sql) {
                Ok(mut stmt) => {
                    let rows = stmt.query_map(params![prefix, upper.as_slice()], |row| {
                        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                    });
                    match rows {
                        Ok(mapped) => mapped.filter_map(|r| r.ok()).collect(),
                        Err(_) => vec![],
                    }
                }
                Err(_) => vec![],
            }
        } else {
            // Prefix is all 0xFF bytes — scan from prefix to end
            let sql = format!(
                "SELECT key, value FROM \"{}\" WHERE key >= ?1 ORDER BY key",
                self.name
            );
            match conn.prepare_cached(&sql) {
                Ok(mut stmt) => {
                    let rows = stmt.query_map(params![prefix], |row| {
                        Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                    });
                    match rows {
                        Ok(mapped) => mapped
                            .filter_map(|r| r.ok())
                            .take_while(|(k, _)| k.starts_with(prefix))
                            .collect(),
                        Err(_) => vec![],
                    }
                }
                Err(_) => vec![],
            }
        };
        self.backend.return_reader(conn);
        let elapsed = start.elapsed();
        if elapsed.as_millis() > 10 && crate::debug_logging() {
            eprintln!(
                "[STORAGE] prefix table={} prefix_len={} result_count={} elapsed_ms={}",
                self.name,
                prefix.len(),
                result.len(),
                elapsed.as_millis()
            );
        }
        result
    }

    /// Range scan: returns all (key, value) pairs where `lower <= key < upper`.
    pub fn range(&self, lower: &[u8], upper: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let start = std::time::Instant::now();
        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(e) => {
                error!(table = %self.name, error = %e, "SqliteTable: range scan failed to get reader");
                return vec![];
            }
        };
        let sql = format!(
            "SELECT key, value FROM \"{}\" WHERE key >= ?1 AND key < ?2 ORDER BY key",
            self.name
        );
        let result = match conn.prepare_cached(&sql) {
            Ok(mut stmt) => {
                let rows = stmt.query_map(params![lower, upper], |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                });
                match rows {
                    Ok(mapped) => mapped.filter_map(|r| r.ok()).collect(),
                    Err(_) => vec![],
                }
            }
            Err(_) => vec![],
        };
        self.backend.return_reader(conn);
        let elapsed = start.elapsed();
        if elapsed.as_millis() > 10 && crate::debug_logging() {
            eprintln!(
                "[STORAGE] range table={} lower_len={} upper_len={} result_count={} elapsed_ms={}",
                self.name,
                lower.len(),
                upper.len(),
                result.len(),
                elapsed.as_millis()
            );
        }
        result
    }

    pub fn count_prefix(&self, prefix: &[u8]) -> anyhow::Result<usize> {
        let upper = compute_prefix_upper_bound(prefix);
        let conn = self.backend.get_reader()?;

        let result = if let Some(ref upper) = upper {
            let sql = format!(
                "SELECT COUNT(*) FROM \"{}\" WHERE key >= ?1 AND key < ?2",
                self.name
            );
            conn.prepare_cached(&sql).and_then(|mut stmt| {
                stmt.query_row(params![prefix, upper.as_slice()], |row| {
                    row.get::<_, i64>(0)
                })
            })
        } else {
            let sql = format!("SELECT COUNT(*) FROM \"{}\" WHERE key >= ?1", self.name);
            conn.prepare_cached(&sql)
                .and_then(|mut stmt| stmt.query_row(params![prefix], |row| row.get::<_, i64>(0)))
        };

        self.backend.return_reader(conn);
        result
            .map(|count| count.max(0) as usize)
            .map_err(anyhow::Error::from)
    }

    /// Iterate over all entries in the table, ordered by key.
    pub fn iter(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let start = std::time::Instant::now();
        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(e) => {
                error!(table = %self.name, error = %e, "SqliteTable: full scan failed to get reader");
                return vec![];
            }
        };
        let sql = format!("SELECT key, value FROM \"{}\" ORDER BY key", self.name);
        let result = match conn.prepare_cached(&sql) {
            Ok(mut stmt) => {
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                });
                match rows {
                    Ok(mapped) => mapped.filter_map(|r| r.ok()).collect(),
                    Err(_) => vec![],
                }
            }
            Err(_) => vec![],
        };
        self.backend.return_reader(conn);
        let elapsed = start.elapsed();
        if elapsed.as_millis() > 10 && crate::debug_logging() {
            eprintln!(
                "[STORAGE] iter table={} result_count={} elapsed_ms={}",
                self.name,
                result.len(),
                elapsed.as_millis()
            );
        }
        result
    }

    // ── Writes (use writer connection via backend) ──

    /// Insert or replace a key-value pair.
    /// For main tables (has_ts=true), auto-provides a zero timestamp for the ts column.
    pub fn insert(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> anyhow::Result<()> {
        self.backend.with_writer(|conn| {
            if self.has_ts {
                let default_ts = [0u8; 16];
                conn.prepare_cached(&self.insert_sql)?.execute(params![
                    key.as_ref(),
                    value.as_ref(),
                    &default_ts[..]
                ])?;
            } else {
                conn.prepare_cached(&self.insert_sql)?
                    .execute(params![key.as_ref(), value.as_ref()])?;
            }
            Ok(())
        })
    }

    /// Remove a key.
    pub fn remove(&self, key: impl AsRef<[u8]>) -> anyhow::Result<()> {
        self.backend.with_writer(|conn| {
            let sql = format!("DELETE FROM \"{}\" WHERE key = ?1", self.name);
            conn.prepare_cached(&sql)?.execute(params![key.as_ref()])?;
            Ok(())
        })
    }

    // ── LWW-specific operations (for _main tables with ts column) ──

    /// Get value + timestamp from a main table.
    pub fn get_with_ts(&self, key: &[u8]) -> anyhow::Result<Option<(Vec<u8>, Vec<u8>)>> {
        let conn = self.backend.get_reader()?;
        let sql = format!("SELECT value, ts FROM \"{}\" WHERE key = ?1", self.name);
        let result = conn.prepare_cached(&sql).and_then(|mut stmt| {
            stmt.query_row(params![key], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .optional()
        });
        self.backend.return_reader(conn);
        Ok(result?)
    }

    /// Atomic LWW upsert: only writes if the new timestamp is greater than the existing one.
    pub fn upsert_lww(&self, key: &[u8], value: &[u8], ts: &[u8]) -> anyhow::Result<()> {
        self.backend.with_writer(|conn| {
            let sql = format!(
                "INSERT INTO \"{}\" (key, value, ts) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, ts = excluded.ts \
                 WHERE excluded.ts > \"{}\".ts",
                self.name, self.name
            );
            conn.prepare_cached(&sql)?
                .execute(params![key, value, ts])?;
            Ok(())
        })
    }

    /// Delete from a main table only if the given timestamp is newer.
    /// Returns true if the delete was applied (not stale).
    pub fn delete_lww(&self, key: &[u8], ts: &[u8]) -> anyhow::Result<bool> {
        // Need to check staleness first, then delete if not stale
        self.backend.with_writer(|conn| {
            // Check if existing entry is newer
            let check_sql = format!("SELECT ts FROM \"{}\" WHERE key = ?1", self.name);
            let existing_ts: Option<Vec<u8>> = conn
                .prepare_cached(&check_sql)?
                .query_row(params![key], |row| row.get::<_, Vec<u8>>(0))
                .optional()?;

            if let Some(existing) = existing_ts {
                if existing.as_slice() >= ts {
                    return Ok(false); // Stale
                }
            }

            let del_sql = format!("DELETE FROM \"{}\" WHERE key = ?1", self.name);
            conn.prepare_cached(&del_sql)?.execute(params![key])?;
            Ok(true)
        })
    }

    /// Batch insert within a transaction (for put_batch_lww).
    /// The caller must wrap this in a write_batch transaction.
    pub fn batch_insert_on_conn(
        &self,
        conn: &Connection,
        key: &[u8],
        value: &[u8],
    ) -> anyhow::Result<()> {
        if self.has_ts {
            let default_ts = [0u8; 16];
            conn.prepare_cached(&self.insert_sql)?
                .execute(params![key, value, &default_ts[..]])?;
        } else {
            conn.prepare_cached(&self.insert_sql)?
                .execute(params![key, value])?;
        }
        Ok(())
    }

    /// Batch LWW upsert within a transaction for main tables.
    pub fn batch_upsert_lww_on_conn(
        &self,
        conn: &Connection,
        key: &[u8],
        value: &[u8],
        ts: &[u8],
    ) -> anyhow::Result<()> {
        conn.prepare_cached(&self.upsert_lww_sql)?
            .execute(params![key, value, ts])?;
        Ok(())
    }

    /// Encode f64 as 8 sortable bytes (same algorithm used when writing the 0x09 index).
    fn encode_sortable_f64(value: f64) -> [u8; 8] {
        let bits = value.to_bits();
        let sortable = if bits & (1 << 63) != 0 {
            !bits
        } else {
            bits ^ (1 << 63)
        };
        sortable.to_be_bytes()
    }

    /// Convert a rusqlite Value into the byte encoding used in the 0x09 order index.
    /// Returns None for Null and Blob (which are not indexed).
    fn sqlite_value_to_order_index_bytes(val: &rusqlite::types::Value) -> Option<Vec<u8>> {
        match val {
            rusqlite::types::Value::Text(s) => Some(s.as_bytes().to_vec()),
            rusqlite::types::Value::Integer(i) => {
                Some(Self::encode_sortable_f64(*i as f64).to_vec())
            }
            rusqlite::types::Value::Real(f) => Some(Self::encode_sortable_f64(*f).to_vec()),
            _ => None,
        }
    }

    /// Equality lookup using the 0x09 ascending order index.
    ///
    /// Executes a prefix scan on:
    ///   [0x09][type][0x00][field][0x00][0x00][enc_v][0x00]
    ///
    /// Every key with this prefix encodes exactly one UID in its final 8 bytes.
    /// Time complexity: O(log N + K) where K = number of matching rows.
    fn filter_via_order_index_eq(
        &self,
        type_name: &str,
        field_name: &str,
        enc_v: &[u8],
    ) -> Vec<u64> {
        use crate::storage::codec::Codec;

        let mut prefix = Codec::encode_order_index_prefix(type_name, field_name, false);
        prefix.extend_from_slice(enc_v);
        prefix.push(0x00);

        self.prefix(&prefix)
            .into_iter()
            .filter_map(|(k, _)| Codec::decode_order_index_uid(&k))
            .filter(|uid| *uid != 0)
            .collect()
    }

    /// How many rows have `field = target`, counted in the order index and
    /// stopping at `cap`. Reads no row data. `None` when the index has no
    /// entry for the value, which does not prove that no row matches.
    pub fn count_field_eq_capped(
        &self,
        type_name: &str,
        field_name: &str,
        target: &rusqlite::types::Value,
        cap: usize,
    ) -> Option<usize> {
        use crate::storage::codec::Codec;

        let cache_key = FilterCacheKey::new(type_name, field_name, "=", target);
        if let Some(cached) = self.filter_cache.lock().unwrap().peek(&cache_key) {
            return (!cached.is_empty()).then(|| cached.len().min(cap));
        }

        let mut lower = Codec::encode_order_index_prefix(type_name, field_name, false);
        lower.extend_from_slice(&Self::sqlite_value_to_order_index_bytes(target)?);
        let mut upper = lower.clone();
        lower.push(0x00);
        upper.push(0x01);

        let conn = self.backend.get_reader().ok()?;
        let count = conn
            .prepare_cached(&format!(
                "SELECT count(*) FROM (SELECT 1 FROM \"{}\" WHERE key >= ?1 AND key < ?2 LIMIT ?3)",
                self.name
            ))
            .and_then(|mut stmt| {
                stmt.query_row(params![lower, upper, cap as i64], |row| row.get::<_, i64>(0))
            });
        self.backend.return_reader(conn);
        match count {
            Ok(n) if n > 0 => Some(n as usize),
            _ => None,
        }
    }

    /// Range scan using the 0x09 ascending order index.
    ///
    /// All ascending entries for (type, field) live in the key range:
    ///   [ encode_order_index_prefix(type, field, false),
    ///     encode_order_index_prefix(type, field, true) )
    ///
    /// For a boundary value enc_v the "boundary prefix" is:
    ///   [0x09][type][0x00][field][0x00][0x00][enc_v][0x00]
    ///
    /// Operator mapping:
    ///   >=  lower = boundary,                    upper = desc_prefix
    ///   >   lower = upper_bound(boundary),       upper = desc_prefix
    ///   <=  lower = asc_prefix,                  upper = upper_bound(boundary)
    ///   <   lower = asc_prefix,                  upper = boundary
    ///
    /// `less_than`: true for < / <=, false for > / >=
    /// `inclusive`: true for <= / >=, false for < / >
    fn filter_via_order_index_range(
        &self,
        type_name: &str,
        field_name: &str,
        enc_v: &[u8],
        less_than: bool,
        inclusive: bool,
    ) -> Vec<u64> {
        use crate::storage::codec::Codec;

        let asc_prefix = Codec::encode_order_index_prefix(type_name, field_name, false);
        let desc_prefix = Codec::encode_order_index_prefix(type_name, field_name, true);

        let mut boundary = asc_prefix.clone();
        boundary.extend_from_slice(enc_v);
        boundary.push(0x00);

        let (lower, upper) = if less_than {
            let lower = asc_prefix;
            let upper = if inclusive {
                compute_prefix_upper_bound(&boundary).unwrap_or(desc_prefix)
            } else {
                boundary
            };
            (lower, upper)
        } else {
            let lower = if inclusive {
                boundary
            } else {
                compute_prefix_upper_bound(&boundary).unwrap_or(desc_prefix.clone())
            };
            let upper = desc_prefix;
            (lower, upper)
        };

        self.range(&lower, &upper)
            .into_iter()
            .filter_map(|(k, _)| Codec::decode_order_index_uid(&k))
            .filter(|uid| *uid != 0)
            .collect()
    }

    /// Filter pushdown: scan the main table for keys matching a specific field name
    /// and apply a comparison operator on the JSON value stored in the blob.
    ///
    /// Key encoding: [0x01][UID:8 bytes big-endian][field_name bytes]
    /// Value encoding: [timestamp:16 bytes][json_payload bytes]
    ///
    /// The SQL query:
    /// 1. Scans all keys with prefix [0x01] that end with the field name suffix
    /// 2. Extracts the JSON payload by skipping the 16-byte timestamp prefix
    /// 3. Applies the comparison operator in SQL via json_extract
    /// 4. Returns the UID bytes (key[1..9]) for matching rows
    ///
    /// `op` must be one of: "=", "!=", ">", "<", ">=", "<=", "LIKE"
    /// `target` is a properly typed SQLite value matching what json_extract returns
    pub fn filter_by_field_value(
        &self,
        type_name: &str,
        field_name: &str,
        op: &str,
        target: rusqlite::types::Value,
    ) -> Vec<u64> {
        let start = std::time::Instant::now();

        let cache_key = FilterCacheKey::new(type_name, field_name, op, &target);
        {
            let mut cache = self.filter_cache.lock().unwrap();
            if let Some(cached) = cache.get(&cache_key) {
                let elapsed = start.elapsed();
                if elapsed.as_millis() > 10 && crate::debug_logging() {
                    eprintln!(
                        "[STORAGE] filter_by_field_value CACHE HIT \
                         table={} type={} field={} op={} result_count={} elapsed_ms={}",
                        self.name,
                        type_name,
                        field_name,
                        op,
                        cached.len(),
                        elapsed.as_millis()
                    );
                }
                return cached.clone();
            }
        }

        let result_vec = if !type_name.is_empty() {
            match Self::sqlite_value_to_order_index_bytes(&target) {
                Some(enc_v) => match op {
                    "=" => {
                        let order_results =
                            self.filter_via_order_index_eq(type_name, field_name, &enc_v);
                        if order_results.is_empty() {
                            self.filter_via_table_scan_impl(field_name, op, target)
                        } else {
                            order_results
                        }
                    }
                    ">" => self
                        .filter_via_order_index_range(type_name, field_name, &enc_v, false, false),
                    ">=" => self
                        .filter_via_order_index_range(type_name, field_name, &enc_v, false, true),
                    "<" => self
                        .filter_via_order_index_range(type_name, field_name, &enc_v, true, false),
                    "<=" => {
                        self.filter_via_order_index_range(type_name, field_name, &enc_v, true, true)
                    }
                    "!=" => {
                        let mut lt = self.filter_via_order_index_range(
                            type_name, field_name, &enc_v, true, false,
                        );
                        let gt = self.filter_via_order_index_range(
                            type_name, field_name, &enc_v, false, false,
                        );
                        lt.extend(gt);
                        lt.sort_unstable();
                        lt.dedup();
                        lt
                    }
                    _ => self.filter_via_table_scan_impl(field_name, op, target),
                },
                None => self.filter_via_table_scan_impl(field_name, op, target),
            }
        } else {
            self.filter_via_table_scan_impl(field_name, op, target)
        };

        let mut cache = self.filter_cache.lock().unwrap();
        cache.put(cache_key, result_vec.clone());

        let elapsed = start.elapsed();
        if elapsed.as_millis() > 10 && crate::debug_logging() {
            eprintln!(
                "[STORAGE] filter_by_field_value \
                 table={} type={} field={} op={} result_count={} elapsed_ms={}",
                self.name,
                type_name,
                field_name,
                op,
                result_vec.len(),
                elapsed.as_millis()
            );
        }
        result_vec
    }

    fn filter_via_table_scan_impl(
        &self,
        field_name: &str,
        op: &str,
        target: rusqlite::types::Value,
    ) -> Vec<u64> {
        let field_bytes = field_name.as_bytes();
        let field_len = field_bytes.len();
        let data_prefix: u8 = 0x01;
        let expected_key_len = 1 + 8 + field_len;

        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(_) => return vec![],
        };

        let sql = format!(
            "SELECT substr(key, 2, 8) FROM \"{}\" \
             WHERE substr(key, 1, 1) = ?1 \
             AND length(key) = ?2 \
             AND substr(key, 10) = ?3 \
             AND json_extract(CAST(substr(value, 17) AS TEXT), '$') {} ?4",
            self.name, op
        );

        let result = (|| -> Result<Vec<u64>, rusqlite::Error> {
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params![
                    &[data_prefix][..],
                    expected_key_len as i64,
                    field_bytes,
                    target,
                ],
                |row| {
                    let uid_bytes: Vec<u8> = row.get(0)?;
                    if uid_bytes.len() == 8 {
                        Ok(byteorder::BigEndian::read_u64(&uid_bytes))
                    } else {
                        Ok(0)
                    }
                },
            )?;
            Ok(rows
                .filter_map(|r| r.ok())
                .filter(|uid| *uid != 0)
                .collect())
        })();

        self.backend.return_reader(conn);
        result.unwrap_or_default()
    }

    /// Filter pushdown for `contains` (string LIKE %target%)
    pub fn filter_by_field_contains(&self, field_name: &str, substring: &str) -> Vec<u64> {
        let field_bytes = field_name.as_bytes();
        let field_len = field_bytes.len();
        let data_prefix: u8 = 0x01;
        let expected_key_len = 1 + 8 + field_len;
        let like_pattern = format!("%{}%", substring);

        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(_) => return vec![],
        };

        let sql = format!(
            "SELECT substr(key, 2, 8) FROM \"{}\" \
             WHERE substr(key, 1, 1) = ?1 \
             AND length(key) = ?2 \
             AND substr(key, 10) = ?3 \
             AND CAST(json_extract(CAST(substr(value, 17) AS TEXT), '$') AS TEXT) LIKE ?4",
            self.name
        );

        let result = (|| -> Result<Vec<u64>, rusqlite::Error> {
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params![
                    &[data_prefix][..],
                    expected_key_len as i64,
                    field_bytes,
                    like_pattern,
                ],
                |row| {
                    let uid_bytes: Vec<u8> = row.get(0)?;
                    if uid_bytes.len() == 8 {
                        Ok(byteorder::BigEndian::read_u64(&uid_bytes))
                    } else {
                        Ok(0)
                    }
                },
            )?;
            Ok(rows
                .filter_map(|r| r.ok())
                .filter(|uid| *uid != 0)
                .collect())
        })();

        self.backend.return_reader(conn);
        result.unwrap_or_default()
    }

    /// Filter pushdown for `in` (value IN set)
    pub fn filter_by_field_in(
        &self,
        type_name: &str,
        field_name: &str,
        target_values: &[rusqlite::types::Value],
    ) -> Vec<u64> {
        if target_values.is_empty() {
            return vec![];
        }

        if !type_name.is_empty() {
            let encoded: Vec<Option<Vec<u8>>> = target_values
                .iter()
                .map(|v| Self::sqlite_value_to_order_index_bytes(v))
                .collect();

            if encoded.iter().all(|e| e.is_some()) {
                let mut uids: Vec<u64> = Vec::new();
                for enc_v in encoded.into_iter().flatten() {
                    let mut these = self.filter_via_order_index_eq(type_name, field_name, &enc_v);
                    uids.append(&mut these);
                }
                uids.sort_unstable();
                uids.dedup();
                return uids;
            }
        }

        let field_bytes = field_name.as_bytes();
        let field_len = field_bytes.len();
        let data_prefix: u8 = 0x01;
        let expected_key_len = 1 + 8 + field_len;

        let conn = match self.backend.get_reader() {
            Ok(c) => c,
            Err(_) => return vec![],
        };

        let placeholders: Vec<String> = target_values
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 4))
            .collect();

        let sql = format!(
            "SELECT substr(key, 2, 8) FROM \"{}\" \
             WHERE substr(key, 1, 1) = ?1 \
             AND length(key) = ?2 \
             AND substr(key, 10) = ?3 \
             AND json_extract(CAST(substr(value, 17) AS TEXT), '$') IN ({})",
            self.name,
            placeholders.join(", ")
        );

        let result = (|| -> Result<Vec<u64>, rusqlite::Error> {
            let mut stmt = conn.prepare(&sql)?;
            let mut all_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
            all_params.push(Box::new(vec![data_prefix]));
            all_params.push(Box::new(expected_key_len as i64));
            all_params.push(Box::new(field_bytes.to_vec()));
            for tv in target_values {
                all_params.push(Box::new(tv.clone()));
            }
            let param_refs: Vec<&dyn rusqlite::types::ToSql> =
                all_params.iter().map(|p| p.as_ref()).collect();

            let rows = stmt.query_map(param_refs.as_slice(), |row| {
                let uid_bytes: Vec<u8> = row.get(0)?;
                if uid_bytes.len() == 8 {
                    Ok(byteorder::BigEndian::read_u64(&uid_bytes))
                } else {
                    Ok(0)
                }
            })?;
            Ok(rows
                .filter_map(|r| r.ok())
                .filter(|uid| *uid != 0)
                .collect())
        })();

        self.backend.return_reader(conn);
        result.unwrap_or_default()
    }
}

// ─────────────────── KvStore Trait Implementations ───────────────────
// Bridge SqliteTable into the sub-crate abstract KvStore traits.

impl auth::state::KvStore for SqliteTable {
    fn kv_insert(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.insert(key, value).map_err(|e| e.to_string())
    }

    fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.get(key.as_ref()).map_err(|e| e.to_string())
    }

    fn kv_remove(&self, key: &[u8]) -> Result<(), String> {
        self.remove(key).map_err(|e| e.to_string())
    }

    fn kv_prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.prefix(prefix)
    }
}

impl permissions::storage::auth_store::KvStore for SqliteTable {
    fn kv_insert(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.insert(key, value).map_err(|e| e.to_string())
    }

    fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.get(key.as_ref()).map_err(|e| e.to_string())
    }

    fn kv_remove(&self, key: &[u8]) -> Result<(), String> {
        self.remove(key).map_err(|e| e.to_string())
    }

    fn kv_prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.prefix(prefix)
    }
}

// ─────────────────── Helpers ───────────────────

/// Compute the exclusive upper bound for a prefix scan.
/// Increments the last byte; handles 0xFF overflow by truncating.
/// Returns None if the prefix is all 0xFF bytes (scan to end of table).
pub fn compute_prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut upper = prefix.to_vec();
    while let Some(last) = upper.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(upper);
        } else {
            upper.pop();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::codec::Codec;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[test]
    fn test_parse_vec_dims_from_ddl() {
        assert_eq!(
            parse_vec_dims_from_ddl(
                "CREATE VIRTUAL TABLE vec_data USING vec0(uid INTEGER PRIMARY KEY, embedding float[384])"
            ),
            Some(384)
        );
        assert_eq!(
            parse_vec_dims_from_ddl(
                "CREATE VIRTUAL TABLE vec_data USING vec0(uid INTEGER PRIMARY KEY, embedding float[1024])"
            ),
            Some(1024)
        );
        assert_eq!(
            parse_vec_dims_from_ddl(
                "CREATE VIRTUAL TABLE vec_data USING vec0(uid INTEGER PRIMARY KEY, embedding FLOAT[768])"
            ),
            Some(768)
        );
        // No float[] column → unknown
        assert_eq!(parse_vec_dims_from_ddl("CREATE TABLE t(a)"), None);
        assert_eq!(
            parse_vec_dims_from_ddl("CREATE VIRTUAL TABLE v USING vec0(uid, embedding)"),
            None
        );
    }

    /// Vector dims are process-wide, so tests that change them must not overlap.
    fn lock_vector_dims() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn test_effective_vector_dims_defaults_and_override() {
        let _dims = lock_vector_dims();
        // Without configuration or env var the default applies.
        let saved = configured_vector_dims();
        std::env::remove_var("VARDADB_VECTOR_DIMS");
        CONFIGURED_VECTOR_DIMS.store(0, Ordering::SeqCst);
        assert_eq!(effective_vector_dims(), DEFAULT_VECTOR_DIMS);

        set_configured_vector_dims(1024);
        assert_eq!(configured_vector_dims(), Some(1024));
        assert_eq!(effective_vector_dims(), 1024);

        // Restore prior state.
        match saved {
            Some(d) => set_configured_vector_dims(d),
            None => CONFIGURED_VECTOR_DIMS.store(0, Ordering::SeqCst),
        }
    }

    #[test]
    fn test_native_search_tables_use_1024_dims_by_default() {
        let _dims = lock_vector_dims();
        let saved = configured_vector_dims();
        let saved_env = std::env::var("VARDADB_VECTOR_DIMS").ok();
        CONFIGURED_VECTOR_DIMS.store(0, Ordering::SeqCst);
        std::env::remove_var("VARDADB_VECTOR_DIMS");

        let dir = tempdir().unwrap();
        let backend = SqliteBackend::new(dir.path().join("default-dims.db")).unwrap();
        backend.create_native_search_tables().unwrap();
        assert_eq!(backend.vector_dims(), 1024);
        let conn = backend.get_reader().unwrap();
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'vec_data'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        backend.return_reader(conn);
        assert!(ddl.contains("float[1024]"), "unexpected vec_data DDL: {ddl}");

        match saved {
            Some(dims) => set_configured_vector_dims(dims),
            None => CONFIGURED_VECTOR_DIMS.store(0, Ordering::SeqCst),
        }
        match saved_env {
            Some(value) => std::env::set_var("VARDADB_VECTOR_DIMS", value),
            None => std::env::remove_var("VARDADB_VECTOR_DIMS"),
        }
    }

    #[test]
    fn test_native_search_tables_report_existing_dims() {
        let _dims = lock_vector_dims();
        let dir = tempdir().unwrap();
        let backend = SqliteBackend::new(dir.path().join("dims.db")).unwrap();
        set_configured_vector_dims(512);
        backend.create_native_search_tables().unwrap();
        assert_eq!(backend.vector_dims(), 512);

        // Reopening the same file must introspect 512 even if config changes.
        drop(backend);
        let reopened = SqliteBackend::new(dir.path().join("dims.db")).unwrap();
        set_configured_vector_dims(384);
        reopened.create_native_search_tables().unwrap();
        assert_eq!(reopened.vector_dims(), 512);

        // Restore default.
        set_configured_vector_dims(DEFAULT_VECTOR_DIMS);
        CONFIGURED_VECTOR_DIMS.store(0, Ordering::SeqCst);
    }

    #[test]
    fn type_index_migration_is_resumable_and_durable() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("legacy.db")).unwrap());
        backend.create_main_table("main").unwrap();
        backend.create_native_search_tables().unwrap();

        backend
            .write_batch(|conn| {
                for uid in 1..=2048u64 {
                    let key = Codec::encode_type_index_key("Post", uid);
                    conn.execute(
                        "INSERT INTO main(key, value, ts) VALUES (?1, X'', X'')",
                        params![key],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        assert!(backend.prepare_node_type_migration("main").unwrap());
        let cursor = Codec::encode_type_index_key("Post", 1);
        backend
            .with_writer(|conn| {
                conn.execute(
                    "UPDATE node_type_index_migrations SET cursor = ?1, complete = 0 WHERE main_table = 'main'",
                    params![cursor],
                )?;
                conn.execute(
                    "INSERT INTO node_types(uid, type_name) VALUES (1, 'Post')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        // Resuming after an already-committed first batch fills only the
        // remaining source keys and atomically records completion.
        backend.run_node_type_index_migration("main").unwrap();
        let conn = backend.get_reader().unwrap();
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_types", [], |row| row.get(0))
            .unwrap();
        let complete: i64 = conn
            .query_row(
                "SELECT complete FROM node_type_index_migrations WHERE main_table = 'main'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        backend.return_reader(conn);
        assert_eq!(indexed, 2048);
        assert_eq!(complete, 1);
        assert!(!backend.prepare_node_type_migration("main").unwrap());
    }

    #[test]
    fn scoped_fts_migration_indexes_uid_and_preserves_candidate_scope() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("scoped.db")).unwrap());
        backend.create_native_search_tables().unwrap();
        backend
            .with_writer(|conn| {
                for uid in 0..1317i64 {
                    conn.execute(
                        "INSERT INTO fts_term_data(uid, field, text_content) VALUES (?1, 'title', 'needle')",
                        params![uid],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        backend.start_fts_scope_index_migration().unwrap();
        backend.wait_for_fts_scope_index().unwrap();

        let conn = backend.get_reader().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM fts_scope_term_data", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1317);
        let mut stmt = conn
            .prepare(
                "SELECT uid FROM fts_scope_term_data WHERE fts_scope_term_data MATCH ?1 AND field = 'title'",
            )
            .unwrap();
        let rows = stmt
            .query_map(["uid:(u17 OR u1316) AND text_content:needle"], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        drop(stmt);
        backend.return_reader(conn);
        assert_eq!(rows, vec!["u17".to_string(), "u1316".to_string()]);
    }

    #[test]
    fn starting_type_index_migration_does_not_block_large_database_open() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("large.db")).unwrap());
        backend.create_main_table("main").unwrap();
        backend.create_native_search_tables().unwrap();
        backend
            .write_batch(|conn| {
                for uid in 1..=100_000u64 {
                    let key = Codec::encode_type_index_key("VerseContent", uid);
                    conn.execute(
                        "INSERT INTO main(key, value, ts) VALUES (?1, X'', X'')",
                        params![key],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let started = std::time::Instant::now();
        backend.start_node_type_index_migration("main").unwrap();
        assert!(
            started.elapsed().as_secs() < 1,
            "starting migration synchronously blocked for {:?}",
            started.elapsed()
        );
        backend.wait_for_node_type_index("main").unwrap();
        let conn = backend.get_reader().unwrap();
        let indexed: i64 = conn
            .query_row("SELECT COUNT(*) FROM node_types", [], |row| row.get(0))
            .unwrap();
        backend.return_reader(conn);
        assert_eq!(indexed, 100_000);
    }

    #[test]
    fn missing_type_index_worker_reports_retained_failure() {
        let dir = tempdir().unwrap();
        let backend = SqliteBackend::new(dir.path().join("failed.db")).unwrap();
        backend.create_main_table("main").unwrap();
        backend.create_native_search_tables().unwrap();
        backend
            .with_writer(|conn| {
                conn.execute(
                    "INSERT INTO node_type_index_migrations(main_table, cursor, complete) VALUES ('main', NULL, 0)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        backend
            .node_type_migration_errors
            .lock()
            .unwrap()
            .insert("main".to_string(), "forced worker failure".to_string());

        let error = backend
            .wait_for_node_type_index("main")
            .expect_err("a failed worker must be observable");
        assert!(error.to_string().contains("forced worker failure"));
    }

    #[test]
    fn test_prefix_upper_bound() {
        assert_eq!(
            compute_prefix_upper_bound(&[0x01, 0x02]),
            Some(vec![0x01, 0x03])
        );
        assert_eq!(compute_prefix_upper_bound(&[0x01, 0xFF]), Some(vec![0x02]));
        assert_eq!(compute_prefix_upper_bound(&[0xFF, 0xFF]), None);
        assert_eq!(compute_prefix_upper_bound(&[0x00]), Some(vec![0x01]));
    }

    #[test]
    fn test_basic_kv_operations() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("test.db")).unwrap());
        backend.create_table("test").unwrap();
        let table = SqliteTable::new("test".to_string(), backend.clone());

        // Insert
        table.insert(b"key1", b"value1").unwrap();
        table.insert(b"key2", b"value2").unwrap();

        // Get
        assert_eq!(table.get(b"key1").unwrap(), Some(b"value1".to_vec()));
        assert_eq!(table.get(b"key2").unwrap(), Some(b"value2".to_vec()));
        assert_eq!(table.get(b"key3").unwrap(), None);

        // Contains
        assert!(table.contains_key(b"key1").unwrap());
        assert!(!table.contains_key(b"key3").unwrap());

        // Remove
        table.remove(b"key1").unwrap();
        assert_eq!(table.get(b"key1").unwrap(), None);

        // Update
        table.insert(b"key2", b"updated").unwrap();
        assert_eq!(table.get(b"key2").unwrap(), Some(b"updated".to_vec()));
    }

    #[test]
    fn test_prefix_scan() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("test.db")).unwrap());
        backend.create_table("test").unwrap();
        let table = SqliteTable::new("test".to_string(), backend.clone());

        table.insert(b"\x01\x00\x00\x01", b"a").unwrap();
        table.insert(b"\x01\x00\x00\x02", b"b").unwrap();
        table.insert(b"\x01\x00\x01\x01", b"c").unwrap();
        table.insert(b"\x02\x00\x00\x01", b"d").unwrap();

        let results = table.prefix(b"\x01\x00\x00");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].1, b"a".to_vec());
        assert_eq!(results[1].1, b"b".to_vec());
    }

    #[test]
    fn test_lww_upsert() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("test.db")).unwrap());
        backend.create_main_table("main").unwrap();
        let table = SqliteTable::new("main".to_string(), backend.clone());

        let key = b"test_key";
        let ts1 = [0u8; 16]; // Timestamp 0
        let mut ts2 = [0u8; 16];
        ts2[15] = 1; // Timestamp 1 (greater)

        // First write
        table.upsert_lww(key, b"first", &ts1).unwrap();
        let (val, ts) = table.get_with_ts(key).unwrap().unwrap();
        assert_eq!(val, b"first".to_vec());
        assert_eq!(ts, ts1.to_vec());

        // Newer write — should succeed
        table.upsert_lww(key, b"second", &ts2).unwrap();
        let (val, _) = table.get_with_ts(key).unwrap().unwrap();
        assert_eq!(val, b"second".to_vec());

        // Stale write — should be ignored
        table.upsert_lww(key, b"stale", &ts1).unwrap();
        let (val, _) = table.get_with_ts(key).unwrap().unwrap();
        assert_eq!(val, b"second".to_vec()); // Still "second"
    }

    #[test]
    fn test_write_batch() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("test.db")).unwrap());
        backend.create_table("test").unwrap();
        let table = SqliteTable::new("test".to_string(), backend.clone());

        backend
            .write_batch(|conn| {
                table.batch_insert_on_conn(conn, b"k1", b"v1")?;
                table.batch_insert_on_conn(conn, b"k2", b"v2")?;
                table.batch_insert_on_conn(conn, b"k3", b"v3")?;
                Ok(())
            })
            .unwrap();

        assert_eq!(table.get(b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(table.get(b"k2").unwrap(), Some(b"v2".to_vec()));
        assert_eq!(table.get(b"k3").unwrap(), Some(b"v3".to_vec()));
    }

    #[test]
    fn test_iter() {
        let dir = tempdir().unwrap();
        let backend = Arc::new(SqliteBackend::new(dir.path().join("test.db")).unwrap());
        backend.create_table("test").unwrap();
        let table = SqliteTable::new("test".to_string(), backend.clone());

        table.insert(b"c", b"3").unwrap();
        table.insert(b"a", b"1").unwrap();
        table.insert(b"b", b"2").unwrap();

        let all = table.iter();
        assert_eq!(all.len(), 3);
        // Should be sorted by key
        assert_eq!(all[0].0, b"a".to_vec());
        assert_eq!(all[1].0, b"b".to_vec());
        assert_eq!(all[2].0, b"c".to_vec());
    }
}
