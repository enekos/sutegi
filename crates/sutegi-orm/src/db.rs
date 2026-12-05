//! The bundled **SQLite** execution layer — sutegi's *single-node* store.
//! Available with the `sqlite` feature (pulls in bundled rusqlite).
//!
//! SQLite is embedded, zero-ops, and single-writer: perfect for one-instance
//! apps and for local state you don't want to run a server for. Use it for a
//! single-pod relational app, or as the backing store for the [`crate::kv`]
//! key/value layer (config, cache, sessions, flags). When you need many
//! replicas sharing one database, reach for the Postgres backend
//! ([`crate::pg::Pg`]) instead — same [`Backend`] API, so the app code doesn't
//! change.
//!
//! [`Db`] is a cheap-to-clone, `Send + Sync` handle over a small connection
//! pool, so it drops straight into [`App::state`](../../sutegi_web/struct.App.html)
//! with no user-visible `Mutex`. File-backed databases run in WAL mode so
//! several pooled connections can read while one writes; an in-memory database
//! is inherently a single connection (a second would be a *different*
//! database), so [`Db::memory`] pins the pool to size 1.

use crate::backend::Backend;
use crate::value::{Dialect, TableSchema, Value, create_table_sql};
use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::DropGuard;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use sutegi_json::Json;

/// Where a pool's connections come from.
enum Source {
    /// A private in-memory database (size-1 pool).
    Memory,
    /// A file on disk, opened in WAL mode.
    File(String),
}

impl Source {
    /// The advisory-lock namespace this database belongs to: two `Db` handles
    /// on the same file contend for the same names; unrelated databases in the
    /// same process don't. In-memory databases are private by construction, so
    /// each pool gets its own namespace.
    fn lock_namespace(&self) -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static MEM_SEQ: AtomicU64 = AtomicU64::new(0);
        match self {
            Source::Memory => format!("mem:{}", MEM_SEQ.fetch_add(1, Ordering::Relaxed)),
            Source::File(path) => format!("file:{path}"),
        }
    }
}

/// The process-wide advisory-lock registry: `namespace ‖ name` entries held by
/// live [`crate::backend::LockGuard`]s. SQLite has no server to coordinate
/// through, so the reach is one OS process (`CapScope::Process`) — the honest
/// analog of Postgres session locks for the single-node store.
///
/// A set of names is valid whatever a panicking holder was doing, so poison is
/// recovered — the release runs in a drop, which must not panic again.
static LOCK_REGISTRY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn lock_registry() -> MutexGuard<'static, BTreeSet<String>> {
    LOCK_REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Inner {
    /// Idle, ready-to-use connections.
    idle: Vec<Pooled>,
    /// Live connections (idle + checked out). Capped at `max_size`.
    open: usize,
}

/// A table-change callback fed by every pooled connection — the SQLite leg
/// of [`crate::watch`]. Boxed so the pool stays hook-agnostic.
type ChangeHook = Arc<dyn Fn(&str) + Send + Sync>;

/// A pooled connection plus, once a change hook is attached, the tables its
/// transactions have written.
struct Pooled {
    conn: Connection,
    changes: Option<Arc<Mutex<Changes>>>,
}

/// Tables written by one connection: `pending` for the open transaction,
/// `committed` for transactions that committed but haven't been reported.
/// Both are sets of table names, so bounded by the schema.
#[derive(Default)]
struct Changes {
    pending: BTreeSet<String>,
    committed: BTreeSet<String>,
}

/// A small blocking SQLite connection pool. Connections are opened lazily up to
/// `max_size` and returned on checkin.
struct SqlitePool {
    source: Source,
    max_size: usize,
    /// Advisory-lock namespace — computed once (memory ids are sequential).
    lock_ns: String,
    /// Change hook reported to after each commit; attached to a connection
    /// at its next checkout (see [`Db::set_change_hook`]).
    change_hook: Mutex<Option<ChangeHook>>,
    state: (Mutex<Inner>, Condvar),
}

impl SqlitePool {
    fn new(source: Source, max_size: usize) -> SqlitePool {
        SqlitePool {
            lock_ns: source.lock_namespace(),
            source,
            max_size: max_size.max(1),
            change_hook: Mutex::new(None),
            state: (
                Mutex::new(Inner {
                    idle: Vec::new(),
                    open: 0,
                }),
                Condvar::new(),
            ),
        }
    }

    fn connect(&self) -> Result<Pooled, String> {
        let conn = match &self.source {
            Source::Memory => Connection::open_in_memory().map_err(|e| e.to_string())?,
            Source::File(path) => {
                let conn = Connection::open(path).map_err(|e| e.to_string())?;
                // WAL lets pooled readers proceed alongside a writer; the busy
                // timeout absorbs brief write contention instead of erroring.
                conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
                    .map_err(|e| e.to_string())?;
                conn
            }
        };
        // Room for an app's worth of distinct statement shapes (rusqlite's
        // default LRU holds 16). Schema changes are safe: prepare_v2
        // re-prepares stale statements transparently.
        conn.set_prepared_statement_cache_capacity(64);
        Ok(Pooled {
            conn,
            changes: None,
        })
    }

    /// Report commits to `hook` from now on. Each connection gets its hooks
    /// at its next checkout, so one checked out across this call misses
    /// that checkout's writes (documented in [`crate::watch`]).
    fn set_change_hook(&self, hook: ChangeHook) {
        *self
            .change_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// Check a connection out, run `f`, and return it to the pool. A connection
    /// is only reused, never silently swapped, so a transaction pinned inside
    /// `f` stays on one connection. Tables committed during `f` are reported
    /// to the change hook once `f` is done — after the commit is visible to
    /// every other connection, never from inside SQLite's commit callback.
    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T, String>) -> Result<T, String> {
        let mut pooled = self.checkout()?;
        let hook = self
            .change_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let slot = DropGuard::new(self, SqlitePool::discard);
        if hook.is_some() && pooled.changes.is_none() {
            pooled.changes = Some(install_change_hooks(&mut pooled.conn)?);
        }
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut pooled.conn)));
        let committed = pooled.changes.as_ref().map(|changes| {
            std::mem::take(
                &mut changes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .committed,
            )
        });
        match outcome {
            Ok(result) => {
                DropGuard::dismiss(slot);
                self.checkin(pooled);
                report(hook.as_ref(), committed);
                result
            }
            Err(payload) => {
                if !pooled.conn.is_autocommit() && pooled.conn.execute_batch("ROLLBACK").is_ok() {
                    DropGuard::dismiss(slot);
                    self.checkin(pooled);
                }
                report(hook.as_ref(), committed);
                std::panic::resume_unwind(payload)
            }
        }
    }

    fn checkout(&self) -> Result<Pooled, String> {
        let (lock, cvar) = &self.state;
        let mut inner = lock.lock().unwrap();
        loop {
            if let Some(conn) = inner.idle.pop() {
                return Ok(conn);
            }
            if inner.open < self.max_size {
                inner.open += 1;
                drop(inner);
                match self.connect() {
                    Ok(conn) => return Ok(conn),
                    Err(e) => {
                        let mut inner = lock.lock().unwrap();
                        inner.open -= 1;
                        cvar.notify_one();
                        return Err(e);
                    }
                }
            }
            inner = cvar.wait(inner).unwrap();
        }
    }

    fn checkin(&self, conn: Pooled) {
        let (lock, cvar) = &self.state;
        let mut inner = lock.lock().unwrap();
        inner.idle.push(conn);
        cvar.notify_one();
    }

    fn discard(&self) {
        let (lock, cvar) = &self.state;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        inner.open = inner.open.saturating_sub(1);
        cvar.notify_one();
    }
}

/// Hand each committed table to `hook`, outside every pool lock.
fn report(hook: Option<&ChangeHook>, committed: Option<BTreeSet<String>>) {
    if let (Some(hook), Some(tables)) = (hook, committed) {
        for table in &tables {
            hook(table);
        }
    }
}

/// Track the tables this connection's transactions write:
///
/// - the **pre-update** hook notes each row change's table as pending. Unlike
///   `update_hook` it also fires for `WITHOUT ROWID` tables, and while it is
///   registered SQLite turns off the truncate optimisation, so an unfiltered
///   `DELETE FROM t` deletes (and reports) row by row instead of silently;
/// - the **commit** hook moves pending tables to committed (it fires just
///   before the commit lands, so [`SqlitePool::with`] reports them only once
///   the statement or transaction has returned);
/// - the **rollback** hook discards pending tables — a rolled-back write
///   never reaches a watcher.
fn install_change_hooks(conn: &mut Connection) -> Result<Arc<Mutex<Changes>>, String> {
    let changes = Arc::new(Mutex::new(Changes::default()));
    // Each hook recovers a poisoned lock: the sets stay valid whatever a
    // panicking holder did, and a panic must not unwind back into SQLite.
    let on_write = changes.clone();
    conn.preupdate_hook(Some(
        move |_action, _db: &str, table: &str, _case: &rusqlite::hooks::PreUpdateCase| {
            let mut c = on_write.lock().unwrap_or_else(PoisonError::into_inner);
            if !c.pending.contains(table) {
                c.pending.insert(table.to_string());
            }
        },
    ))
    .map_err(|e| e.to_string())?;
    let on_commit = changes.clone();
    conn.commit_hook(Some(move || {
        let mut c = on_commit.lock().unwrap_or_else(PoisonError::into_inner);
        let pending = std::mem::take(&mut c.pending);
        c.committed.extend(pending);
        false // let the commit proceed
    }))
    .map_err(|e| e.to_string())?;
    let on_rollback = changes.clone();
    conn.rollback_hook(Some(move || {
        on_rollback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .clear();
    }))
    .map_err(|e| e.to_string())?;
    Ok(changes)
}

/// A pooled SQLite handle: cheap to [`clone`](Clone), `Send + Sync`, and a
/// [`Backend`]. Share it across worker threads by cloning (it's an `Arc`
/// inside) or by handing it to [`App::state`](../../sutegi_web/struct.App.html).
#[derive(Clone)]
pub struct Db {
    pool: Arc<SqlitePool>,
}

impl Db {
    /// Open a private in-memory database (great for tests and demos). Always a
    /// single connection — the data lives only as long as this `Db`.
    pub fn memory() -> Result<Db, String> {
        let db = Db {
            pool: Arc::new(SqlitePool::new(Source::Memory, 1)),
        };
        // Materialize the single connection now so the DB exists eagerly.
        db.pool.with(|_| Ok(()))?;
        Ok(db)
    }

    /// Open (or create) a database file with a small default pool (WAL mode).
    /// Use [`Db::open_pool`] to size the pool to your worker count.
    pub fn open(path: &str) -> Result<Db, String> {
        Db::open_pool(path, 4)
    }

    /// Open (or create) a database file with a pool of `size` connections.
    pub fn open_pool(path: &str, size: usize) -> Result<Db, String> {
        let db = Db {
            pool: Arc::new(SqlitePool::new(Source::File(path.to_string()), size)),
        };
        // Fail fast if the file can't be opened / WAL can't be set.
        db.pool.with(|_| Ok(()))?;
        Ok(db)
    }

    /// Register a table-change callback on every pooled connection (current
    /// and future) — the SQLite leg of [`crate::watch`]. The callback fires
    /// synchronously inside each write on this process's pool; writes from
    /// *other* processes on the same file are invisible (`live_queries:
    /// process` — believe the capability).
    pub fn set_change_hook(&self, hook: std::sync::Arc<dyn Fn(&str) + Send + Sync>) {
        self.pool.set_change_hook(hook);
    }

    /// Open the file named by the `env_key` environment variable, or fall back
    /// to an in-memory database when it is unset — the common "persist in
    /// prod, ephemeral in dev/tests" shape.
    ///
    /// ```ignore
    /// let db = Db::open_or_memory("DATABASE_PATH");
    /// ```
    pub fn open_or_memory(env_key: &str) -> Db {
        match std::env::var(env_key) {
            Ok(path) => Db::open(&path).expect("open database"),
            Err(_) => Db::memory().expect("open in-memory database"),
        }
    }

    /// Run `f` inside a transaction on a single pinned connection: `BEGIN`, then
    /// `COMMIT` on `Ok` or `ROLLBACK` on `Err`. The closure receives a [`Tx`],
    /// which is a [`Backend`], so the whole query builder + `Model` surface
    /// works inside the transaction.
    pub fn transaction<T>(&self, f: impl FnOnce(&Tx) -> Result<T, String>) -> Result<T, String> {
        self.transaction_begin("BEGIN", f)
    }

    /// [`transaction`](Db::transaction) at an explicit isolation level.
    /// SQLite is always serializable; levels map to *when the write lock is
    /// taken*: `Serializable` → `BEGIN EXCLUSIVE`, `RepeatableRead` →
    /// `BEGIN IMMEDIATE` (write intent up front — no deferred-upgrade
    /// deadlock race), `ReadCommitted` → plain `BEGIN`. Stronger than asked
    /// is honest; weaker would not be.
    pub fn transaction_with<T>(
        &self,
        isolation: crate::backend::Isolation,
        f: impl FnOnce(&Tx) -> Result<T, String>,
    ) -> Result<T, String> {
        use crate::backend::Isolation;
        let begin = match isolation {
            Isolation::ReadCommitted => "BEGIN",
            Isolation::RepeatableRead => "BEGIN IMMEDIATE",
            Isolation::Serializable => "BEGIN EXCLUSIVE",
        };
        self.transaction_begin(begin, f)
    }

    fn transaction_begin<T>(
        &self,
        begin: &str,
        f: impl FnOnce(&Tx) -> Result<T, String>,
    ) -> Result<T, String> {
        self.pool.with(|conn| {
            conn.execute_batch(begin).map_err(|e| e.to_string())?;
            let tx = Tx {
                conn: RefCell::new(conn),
            };
            match f(&tx) {
                Ok(value) => {
                    let committed = tx.conn.borrow_mut().execute_batch("COMMIT");
                    match committed {
                        Ok(()) => Ok(value),
                        Err(error) => {
                            let _ = tx.conn.borrow_mut().execute_batch("ROLLBACK");
                            Err(error.to_string())
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.conn.borrow_mut().execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })
    }
}

/// Run one query on a checked-out connection and collect rows as JSON objects.
/// Statements are prepared through the per-connection cache: repeated shapes
/// (the query builder emits stable SQL) skip the SQLite parse/plan step.
fn query_conn(conn: &Connection, sql: &str, params: &[Value]) -> Result<Vec<Json>, String> {
    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
    let col_names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let bound: Vec<SqlValue> = params.iter().map(to_sql).collect();
    let rows = stmt
        .query_map(params_from_iter(bound), |row| {
            let mut obj = BTreeMap::new();
            for (i, name) in col_names.iter().enumerate() {
                let v: SqlValue = row.get(i)?;
                obj.insert(name.clone(), sql_to_json(v));
            }
            Ok(Json::Obj(obj))
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn execute_conn(conn: &Connection, sql: &str, params: &[Value]) -> Result<usize, String> {
    let bound: Vec<SqlValue> = params.iter().map(to_sql).collect();
    let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
    stmt.execute(params_from_iter(bound))
        .map_err(|e| e.to_string())
}

/// `INSERT INTO … VALUES (…)` returning the new rowid — shared by [`Db`] / [`Tx`].
fn insert_conn(conn: &Connection, table: &str, cols: &[(&str, Value)]) -> Result<i64, String> {
    crate::builder::validate_write_idents(table, cols, &[])?;
    let names: Vec<&str> = cols.iter().map(|(n, _)| *n).collect();
    let placeholders = vec!["?"; cols.len()].join(", ");
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        table,
        names.join(", "),
        placeholders
    );
    let bound: Vec<SqlValue> = cols.iter().map(|(_, v)| to_sql(v)).collect();
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    stmt.execute(params_from_iter(bound))
        .map_err(|e| e.to_string())?;
    Ok(conn.last_insert_rowid())
}

/// `INSERT … ON CONFLICT(conflict) DO UPDATE …` returning the rowid.
fn upsert_conn(
    conn: &Connection,
    table: &str,
    cols: &[(&str, Value)],
    conflict: &str,
    pk: &str,
) -> Result<i64, String> {
    crate::builder::validate_write_idents(table, cols, &[conflict, pk])?;
    let names: Vec<&str> = cols.iter().map(|(n, _)| *n).collect();
    let placeholders = vec!["?"; cols.len()].join(", ");
    let updates: Vec<String> = names
        .iter()
        .filter(|n| **n != conflict)
        .map(|n| format!("{} = excluded.{}", n, n))
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT({}) DO UPDATE SET {} RETURNING {}",
        table,
        names.join(", "),
        placeholders,
        conflict,
        updates.join(", "),
        pk
    );
    let rows = query_conn(
        conn,
        &sql,
        &cols.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(),
    )?;
    rows.first()
        .and_then(|row| row.get(pk))
        .and_then(Json::as_i64)
        .ok_or_else(|| format!("upsert did not return integer primary key `{pk}`"))
}

/// Map a SQLite declared column type back to a [`ColType`]. JSON- and
/// vector-typed columns are stored as `TEXT`, so they reflect back as `Text` —
/// the diff compares storage types, so this collapse never produces a false
/// change (see [`ColType::storage`](crate::value::ColType::storage)).
fn sqlite_coltype(decl: &str) -> crate::value::ColType {
    use crate::value::ColType;
    match decl.to_ascii_uppercase().as_str() {
        "INTEGER" => ColType::Integer,
        "REAL" => ColType::Real,
        "BOOLEAN" => ColType::Boolean,
        _ => ColType::Text,
    }
}

/// Reflect every user table's schema out of a SQLite connection via `PRAGMA`.
/// Shared by [`Db`] and [`Tx`].
fn introspect_sqlite(conn: &Connection) -> Result<Vec<TableSchema>, String> {
    use crate::value::{Column, ForeignKey, Index, parse_default_literal};

    let s = |j: &Json, k: &str| j.get(k).and_then(Json::as_str).unwrap_or("").to_string();
    let i = |j: &Json, k: &str| j.get(k).and_then(Json::as_i64).unwrap_or(0);

    // User tables only: skip sqlite internals and our own migration ledger.
    let tables = query_conn(
        conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '\\_sutegi\\_%' ESCAPE '\\' \
         ORDER BY name",
        &[],
    )?;

    let mut out = Vec::new();
    for t in &tables {
        let table = s(t, "name");
        let mut schema = TableSchema::new(table.clone());

        let cols = query_conn(
            conn,
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?)",
            &[Value::Text(table.clone())],
        )?;
        for c in &cols {
            let mut col = Column::new(s(c, "name"), sqlite_coltype(&s(c, "type")));
            let is_pk = i(c, "pk") > 0;
            // `INTEGER PRIMARY KEY` reports notnull=0, but a key is never null.
            if i(c, "notnull") == 0 && !is_pk {
                col = col.nullable();
            }
            if is_pk {
                col = col.primary();
            }
            if let Some(d) = c.get("dflt_value").and_then(Json::as_str)
                && let Some(v) = parse_default_literal(d)
            {
                col = col.default(v);
            }
            schema.columns.push(col);
        }

        // Indexes: origin 'u' is a UNIQUE constraint's auto-index (fold single
        // columns back into the column's `unique` flag); 'c' is a named
        // secondary index; 'pk' is the primary key (skip).
        let idx_list = query_conn(
            conn,
            "SELECT name, \"unique\", origin FROM pragma_index_list(?)",
            &[Value::Text(table.clone())],
        )?;
        for idx in &idx_list {
            let name = s(idx, "name");
            let origin = s(idx, "origin");
            let unique = i(idx, "unique") == 1;
            if origin == "pk" {
                continue;
            }
            let cols = query_conn(
                conn,
                "SELECT name FROM pragma_index_info(?) ORDER BY seqno",
                &[Value::Text(name.clone())],
            )?;
            let columns: Vec<String> = cols.iter().map(|c| s(c, "name")).collect();
            if origin == "u" && columns.len() == 1 {
                if let Some(col) = schema.columns.iter_mut().find(|c| c.name == columns[0]) {
                    col.unique = true;
                }
                continue;
            }
            schema.indexes.push(Index {
                name,
                columns,
                unique,
            });
        }

        let fks = query_conn(
            conn,
            "SELECT \"table\", \"from\", \"to\", on_delete FROM pragma_foreign_key_list(?)",
            &[Value::Text(table.clone())],
        )?;
        for fk in &fks {
            schema.foreign_keys.push(ForeignKey {
                column: s(fk, "from"),
                ref_table: s(fk, "table"),
                ref_column: s(fk, "to"),
                on_delete: crate::value::FkAction::from_sql(&s(fk, "on_delete")),
            });
        }

        out.push(schema.normalized());
    }
    Ok(out)
}

impl Backend for Db {
    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Json>, String> {
        crate::trace::statement("sqlite", sql, || {
            self.pool.with(|conn| query_conn(conn, sql, params))
        })
    }

    fn execute(&self, sql: &str, params: &[Value]) -> Result<usize, String> {
        crate::trace::statement("sqlite", sql, || {
            self.pool.with(|conn| execute_conn(conn, sql, params))
        })
    }

    // SQLite uses the implicit rowid / `last_insert_rowid()`, so the named
    // primary key is not needed here.
    fn insert(&self, table: &str, cols: &[(&str, Value)], _pk: &str) -> Result<i64, String> {
        crate::trace::write("sqlite", "INSERT", table, || {
            self.pool.with(|conn| insert_conn(conn, table, cols))
        })
    }

    fn upsert(
        &self,
        table: &str,
        cols: &[(&str, Value)],
        conflict: &str,
        pk: &str,
    ) -> Result<i64, String> {
        crate::trace::write("sqlite", "UPSERT", table, || {
            self.pool
                .with(|conn| upsert_conn(conn, table, cols, conflict, pk))
        })
    }

    fn migrate(&self, schema: &TableSchema) -> Result<(), String> {
        self.pool.with(|conn| {
            conn.execute_batch(&create_table_sql(schema, Dialect::Sqlite))
                .map_err(|e| e.to_string())
        })
    }

    fn introspect(&self) -> Result<Vec<TableSchema>, String> {
        self.pool.with(|conn| introspect_sqlite(conn))
    }

    fn capabilities(&self) -> crate::backend::BackendCaps {
        // Mostly-off on purpose: bundled SQLite ships JSON1/FTS5/RETURNING,
        // but a capability describes the *framework surface*, and those have
        // none yet. Bits flip here as feature milestones land.
        crate::backend::BackendCaps {
            advisory_locks: crate::backend::CapScope::Process,
            isolation_levels: true,
            returning_dml: true,
            json_path: true,
            fts: true,
            live_queries: crate::backend::CapScope::Process,
            ..crate::backend::BackendCaps::none("sqlite")
        }
    }

    /// Process-scoped named locks via the registry: two `Db` handles on the
    /// same file contend, unrelated databases don't. See
    /// [`Source::lock_namespace`].
    fn try_lock(&self, name: &str) -> Result<Option<crate::backend::LockGuard>, String> {
        let key = format!("{}\u{1f}{name}", self.pool.lock_ns);
        if !lock_registry().insert(key.clone()) {
            return Ok(None);
        }
        let release = DropGuard::new(key, |key: String| {
            lock_registry().remove(&key);
        });
        Ok(Some(crate::backend::LockGuard::new(
            name,
            Box::new(release),
        )))
    }
}

impl crate::backend::Transactional for Db {
    fn run_in_tx(
        &self,
        f: &mut dyn FnMut(&dyn Backend) -> Result<(), String>,
    ) -> Result<(), String> {
        self.transaction(|tx| f(tx))
    }

    fn run_in_tx_with(
        &self,
        isolation: crate::backend::Isolation,
        f: &mut dyn FnMut(&dyn Backend) -> Result<(), String>,
    ) -> Result<(), String> {
        self.transaction_with(isolation, |tx| f(tx))
    }
}

/// A transaction handle: a [`Backend`] pinned to a single connection for the
/// duration of a [`Db::transaction`] closure. Uses interior mutability because
/// the trait takes `&self` while `rusqlite` wants `&mut` for `execute`.
pub struct Tx<'a> {
    conn: RefCell<&'a mut Connection>,
}

impl Backend for Tx<'_> {
    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Json>, String> {
        crate::trace::statement("sqlite", sql, || {
            let conn = self.conn.borrow();
            query_conn(&conn, sql, params)
        })
    }

    /// Same store, same honesty — RETURNING works inside the transaction,
    /// but no advisory locks (take them on the [`Db`] before `transaction()`)
    /// and no nested isolation.
    fn capabilities(&self) -> crate::backend::BackendCaps {
        crate::backend::BackendCaps {
            returning_dml: true,
            json_path: true,
            fts: true,
            ..crate::backend::BackendCaps::none("sqlite")
        }
    }

    fn execute(&self, sql: &str, params: &[Value]) -> Result<usize, String> {
        crate::trace::statement("sqlite", sql, || {
            let conn = self.conn.borrow();
            execute_conn(&conn, sql, params)
        })
    }

    fn insert(&self, table: &str, cols: &[(&str, Value)], _pk: &str) -> Result<i64, String> {
        crate::trace::write("sqlite", "INSERT", table, || {
            let conn = self.conn.borrow();
            insert_conn(&conn, table, cols)
        })
    }

    fn upsert(
        &self,
        table: &str,
        cols: &[(&str, Value)],
        conflict: &str,
        pk: &str,
    ) -> Result<i64, String> {
        crate::trace::write("sqlite", "UPSERT", table, || {
            let conn = self.conn.borrow();
            upsert_conn(&conn, table, cols, conflict, pk)
        })
    }

    fn migrate(&self, schema: &TableSchema) -> Result<(), String> {
        self.conn
            .borrow()
            .execute_batch(&create_table_sql(schema, Dialect::Sqlite))
            .map_err(|e| e.to_string())
    }

    fn introspect(&self) -> Result<Vec<TableSchema>, String> {
        introspect_sqlite(&self.conn.borrow())
    }
}

fn to_sql(v: &Value) -> SqlValue {
    match v {
        Value::Null => SqlValue::Null,
        Value::Int(i) => SqlValue::Integer(*i),
        Value::Real(r) => SqlValue::Real(*r),
        Value::Text(s) => SqlValue::Text(s.clone()),
        Value::Bool(b) => SqlValue::Integer(if *b { 1 } else { 0 }),
        // SQLite has no JSON or vector type: store the canonical serialization
        // as TEXT. The typed row extractors parse it back on the way out.
        Value::Json(j) => SqlValue::Text(j.to_string()),
        Value::Vector(vec) => SqlValue::Text(crate::value::vector_to_text(vec)),
    }
}

fn sql_to_json(v: SqlValue) -> Json {
    match v {
        SqlValue::Null => Json::Null,
        SqlValue::Integer(i) => Json::int(i),
        SqlValue::Real(r) => Json::num(r),
        SqlValue::Text(s) => Json::str(s),
        SqlValue::Blob(b) => Json::str(String::from_utf8_lossy_owned(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{ColType, Column};
    use crate::{DeleteBuilder, QueryBuilder, UpdateBuilder};

    impl Db {
        fn execute_batch_for_test(&self, sql: &str) {
            self.pool
                .with(|c| c.execute_batch(sql).map_err(|e| e.to_string()))
                .unwrap();
        }
    }

    fn todos_schema() -> TableSchema {
        TableSchema::new("todos")
            .column(Column::new("id", ColType::Integer).primary())
            .column(Column::new("title", ColType::Text))
            .column(Column::new("done", ColType::Boolean))
    }

    #[test]
    fn sqlite_capabilities_advertise_process_locks_only() {
        let db = Db::memory().unwrap();
        let caps = db.capabilities();
        assert_eq!(caps.advisory_locks, crate::backend::CapScope::Process);
        assert!(caps.json_path && caps.fts && !caps.json_contains);
        assert!(!caps.listen_notify);
    }

    #[test]
    fn advisory_locks_exclude_within_a_namespace() {
        let db = Db::memory().unwrap();
        let guard = db.try_lock("job").unwrap().expect("first acquire");
        assert_eq!(guard.name(), "job");
        // Same handle and a clone both see it held.
        assert!(db.try_lock("job").unwrap().is_none());
        assert!(db.clone().try_lock("job").unwrap().is_none());
        // Another name is free; another (memory) database is a new namespace.
        assert!(db.try_lock("other").unwrap().is_some());
        assert!(Db::memory().unwrap().try_lock("job").unwrap().is_some());
        // Dropping the guard releases.
        drop(guard);
        assert!(db.try_lock("job").unwrap().is_some());
    }

    #[test]
    fn advisory_locks_share_a_namespace_per_file() {
        let dir = std::env::temp_dir().join(format!("sutegi-locks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("locks.db");
        let path = path.to_str().unwrap();
        let a = Db::open(path).unwrap();
        let b = Db::open(path).unwrap(); // an independent pool on the same file
        let _guard = a.try_lock("job").unwrap().expect("first acquire");
        assert!(b.try_lock("job").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn join_without_a_selection_keeps_the_base_rows_ids() {
        let db = Db::memory().unwrap();
        db.execute_batch_for_test(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT); \
             CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, user_id INTEGER); \
             INSERT INTO users (id, name) VALUES (7, 'ada'); \
             INSERT INTO posts (id, title, user_id) VALUES (1, 'hello', 7);",
        );
        let rows = db
            .select(&QueryBuilder::table("posts").join("users", "users.id", "posts.user_id"))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("id").and_then(Json::as_i64), Some(1));
        assert_eq!(rows[0].get("title").and_then(Json::as_str), Some("hello"));
    }

    #[test]
    fn count_and_paginate_honour_group_by_and_distinct() {
        let db = Db::memory().unwrap();
        db.execute_batch_for_test(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, owner TEXT); \
             INSERT INTO items (owner) VALUES ('a'), ('a'), ('b');",
        );
        let grouped = QueryBuilder::table("items")
            .select(&["owner"])
            .group_by(&["owner"]);
        assert_eq!(db.count(&grouped).unwrap(), 2);
        let distinct = QueryBuilder::table("items").select(&["owner"]).distinct();
        assert_eq!(db.count(&distinct).unwrap(), 2);
        let page = db
            .paginate(&distinct.clone().order_by("owner", false), 1, 10)
            .unwrap();
        assert_eq!((page.total, page.items.len()), (2, 2));
    }

    #[test]
    fn paginate_rejects_an_overflowing_offset() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        let err = db
            .paginate(&QueryBuilder::table("todos"), i64::MAX, 2)
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains("page"), "{err}");
    }

    #[test]
    fn returning_dml_round_trips() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        db.insert(
            "todos",
            &[
                ("title", Value::Text("a".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();

        let rows = db
            .update_returning(
                &UpdateBuilder::table("todos")
                    .set("done", Value::Bool(true))
                    .filter("title", "=", Value::Text("a".into()))
                    .returning(&["id", "done"]),
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("done").and_then(Json::as_i64), Some(1));

        let rows = db
            .delete_returning(
                &DeleteBuilder::table("todos")
                    .filter("done", "=", Value::Bool(true))
                    .returning(&["title"]),
            )
            .unwrap();
        assert_eq!(rows[0].get("title").and_then(Json::as_str), Some("a"));
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 0);
    }

    #[test]
    fn transaction_with_all_levels_and_lock_noop() {
        use crate::backend::Isolation;
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        for iso in [
            Isolation::ReadCommitted,
            Isolation::RepeatableRead,
            Isolation::Serializable,
        ] {
            db.transaction_with(iso, |tx| {
                tx.insert(
                    "todos",
                    &[
                        ("title", Value::Text(format!("{iso:?}"))),
                        ("done", Value::Bool(false)),
                    ],
                    "id",
                )
            })
            .unwrap();
        }
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 3);

        // for_update is a documented no-op on SQLite; skip_locked errors.
        assert!(
            db.select(&QueryBuilder::table("todos").for_update())
                .is_ok()
        );
        assert!(
            db.select(&QueryBuilder::table("todos").for_update().skip_locked())
                .is_err()
        );
    }

    #[test]
    fn insert_many_default_batches_on_sqlite() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        let rows: Vec<Vec<Value>> = (0..777)
            .map(|i| vec![Value::Text(format!("t{i}")), Value::Bool(i % 2 == 0)])
            .collect();
        let n = db.insert_many("todos", &["title", "done"], &rows).unwrap();
        assert_eq!(n, 777);
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 777);
    }

    #[test]
    fn json_path_queries_round_trip() {
        use crate::value::ColType;
        let db = Db::memory().unwrap();
        db.migrate(
            &TableSchema::new("docs")
                .column(Column::new("id", ColType::Integer).primary())
                .column(Column::new("meta", ColType::Json)),
        )
        .unwrap();
        let doc = |views: i64, kind: &str| {
            Value::Json(Json::obj(vec![
                ("kind", Json::str(kind)),
                ("stats", Json::obj(vec![("views", Json::int(views))])),
            ]))
        };
        db.insert("docs", &[("meta", doc(9, "post"))], "id")
            .unwrap();
        db.insert("docs", &[("meta", doc(100, "post"))], "id")
            .unwrap();
        db.insert("docs", &[("meta", doc(3, "page"))], "id")
            .unwrap();

        // Numeric comparison happens as numbers (9 < 100, not "9" > "100").
        let hot = db
            .select(&QueryBuilder::table("docs").where_json(
                "meta",
                "$.stats.views",
                ">",
                Value::Int(50),
            ))
            .unwrap();
        assert_eq!(hot.len(), 1);

        // Projection + count through the same dialect-aware path.
        let projected = db
            .select(
                &QueryBuilder::table("docs")
                    .select(&["id"])
                    .select_json("meta", "$.kind", "kind")
                    .order_by("id", false),
            )
            .unwrap();
        assert_eq!(
            projected[0].get("kind").and_then(Json::as_str),
            Some("post")
        );
        assert_eq!(
            db.count(&QueryBuilder::table("docs").where_json(
                "meta",
                "$.kind",
                "=",
                Value::Text("post".into()),
            ))
            .unwrap(),
            2
        );

        // Containment is honestly unsupported here.
        let err = db
            .select(
                &QueryBuilder::table("docs")
                    .where_json_contains("meta", Json::obj(vec![("kind", Json::str("post"))])),
            )
            .unwrap_err();
        assert!(err.contains("json_contains"), "{err}");
    }

    #[test]
    fn with_lock_times_out_as_none() {
        let db = Db::memory().unwrap();
        let _held = db.try_lock("busy").unwrap().unwrap();
        let ran = db
            .with_lock("busy", std::time::Duration::from_millis(60), || Ok(true))
            .unwrap();
        assert_eq!(ran, None);
        // And runs once the holder is gone.
        drop(_held);
        let ran = db
            .with_lock("busy", std::time::Duration::from_millis(60), || Ok(true))
            .unwrap();
        assert_eq!(ran, Some(true));
    }

    #[test]
    fn migrate_insert_select_roundtrip() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        let id = db
            .insert(
                "todos",
                &[
                    ("title", Value::Text("ship sutegi".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )
            .unwrap();
        assert_eq!(id, 1);

        let rows = db
            .select(&QueryBuilder::table("todos").select(&["id", "title", "done"]))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("title").unwrap(), &Json::str("ship sutegi"));
        assert_eq!(rows[0].get("id").unwrap(), &Json::int(1));
    }

    #[test]
    fn update_delete_and_transaction() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        db.insert(
            "todos",
            &[
                ("title", Value::Text("a".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();

        let (sql, params) = UpdateBuilder::table("todos")
            .set("done", Value::Bool(true))
            .filter("id", "=", Value::Int(1))
            .build()
            .unwrap();
        assert_eq!(db.execute(&sql, &params).unwrap(), 1);

        // Rollback leaves state untouched. Note the closure uses the Backend
        // API on `&Tx` — the transaction seam is backend-agnostic now.
        let _ = db.transaction(|tx| {
            tx.insert(
                "todos",
                &[
                    ("title", Value::Text("b".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )?;
            Err::<(), String>("boom".into())
        });
        assert_eq!(db.select(&QueryBuilder::table("todos")).unwrap().len(), 1);

        db.transaction(|tx| {
            tx.insert(
                "todos",
                &[
                    ("title", Value::Text("c".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.select(&QueryBuilder::table("todos")).unwrap().len(), 2);

        let (dsql, dparams) = DeleteBuilder::table("todos")
            .filter("id", "=", Value::Int(1))
            .build()
            .unwrap();
        assert_eq!(db.execute(&dsql, &dparams).unwrap(), 1);
    }

    #[test]
    fn failed_commit_rolls_back_before_returning_the_connection_to_the_pool() {
        let db = Db::memory().unwrap();
        db.execute("PRAGMA foreign_keys = ON", &[]).unwrap();
        db.execute("CREATE TABLE parents (id INTEGER PRIMARY KEY)", &[])
            .unwrap();
        db.execute(
            "CREATE TABLE children (parent_id INTEGER REFERENCES parents(id) \
             DEFERRABLE INITIALLY DEFERRED)",
            &[],
        )
        .unwrap();

        let error = db
            .transaction(|tx| {
                tx.execute("INSERT INTO children (parent_id) VALUES (999)", &[])?;
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("FOREIGN KEY"), "got: {error}");
        assert_eq!(db.count(&QueryBuilder::table("children")).unwrap(), 0);
        db.execute("CREATE TABLE after_failed_commit (id INTEGER)", &[])
            .unwrap();
    }

    #[test]
    fn transaction_panic_releases_the_only_pool_slot() {
        let db = Db::memory().unwrap();
        db.execute("CREATE TABLE items (id INTEGER)", &[]).unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = db.transaction(|_| -> Result<(), String> { panic!("application panic") });
        }));

        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(db.query("SELECT COUNT(*) FROM items", &[]));
        });
        let result = receive
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("panicking transaction leaked the pool's only slot");
        result.unwrap();
    }

    #[test]
    fn count_exists_paginate_upsert() {
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        for i in 0..7 {
            db.insert(
                "todos",
                &[
                    ("title", Value::Text(format!("t{i}"))),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )
            .unwrap();
        }
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 7);
        assert!(
            db.exists(&QueryBuilder::table("todos").filter("id", "=", Value::Int(3)))
                .unwrap()
        );
        assert!(
            !db.exists(&QueryBuilder::table("todos").filter("id", "=", Value::Int(99)))
                .unwrap()
        );

        let page = db
            .paginate(&QueryBuilder::table("todos").order_by("id", false), 2, 3)
            .unwrap();
        assert_eq!(page.total, 7);
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.total_pages(), 3);
        assert!(page.has_next() && page.has_prev());

        // UPSERT on the primary key: second call updates, doesn't duplicate.
        let upserted_id = db
            .upsert(
                "todos",
                &[
                    ("id", Value::Int(1)),
                    ("title", Value::Text("upserted".into())),
                    ("done", Value::Bool(true)),
                ],
                "id",
                "id",
            )
            .unwrap();
        assert_eq!(upserted_id, 1);
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 7);
        let row = db
            .query_one("SELECT title FROM todos WHERE id = 1", &[])
            .unwrap()
            .unwrap();
        assert_eq!(row.get("title").unwrap(), &Json::str("upserted"));
    }

    #[test]
    fn clone_shares_one_database() {
        // A cloned handle shares the same pool, so writes are visible across
        // clones — this is what makes `Db` safe to hand to `App::state`.
        let db = Db::memory().unwrap();
        db.migrate(&todos_schema()).unwrap();
        let db2 = db.clone();
        db2.insert(
            "todos",
            &[
                ("title", Value::Text("shared".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
        assert_eq!(db.count(&QueryBuilder::table("todos")).unwrap(), 1);
    }

    #[test]
    fn pooled_file_db_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Db>();
    }

    #[test]
    fn introspect_round_trips_a_migrated_schema() {
        use crate::value::{FkAction, TableSchema};

        let db = Db::memory().unwrap();

        // A parent, then a child exercising every IR feature: unique column,
        // integer default, secondary index, unique index, and a foreign key.
        let users = TableSchema::new("users")
            .column(Column::new("id", ColType::Integer).primary())
            .column(Column::new("email", ColType::Text).unique());
        let posts = TableSchema::new("posts")
            .column(Column::new("id", ColType::Integer).primary())
            .column(Column::new("title", ColType::Text))
            .column(Column::new("body", ColType::Text).nullable())
            .column(Column::new("views", ColType::Integer).default(Value::Int(0)))
            .column(Column::new("slug", ColType::Text))
            .column(Column::new("user_id", ColType::Integer))
            .foreign_key("user_id", "users", "id", FkAction::Cascade)
            .index(&["user_id"])
            .unique_index(&["slug"]);

        db.migrate(&users).unwrap();
        db.migrate(&posts).unwrap();

        let reflected = db.introspect().unwrap();
        assert_eq!(reflected.len(), 2);

        // Introspection lists tables alphabetically: posts, users.
        let got_posts = reflected.iter().find(|t| t.table == "posts").unwrap();
        assert_eq!(
            got_posts,
            &posts.normalized(),
            "posts schema did not round-trip"
        );

        let got_users = reflected.iter().find(|t| t.table == "users").unwrap();
        assert_eq!(
            got_users,
            &users.normalized(),
            "users schema did not round-trip"
        );
    }

    #[test]
    fn introspect_skips_the_migration_ledger() {
        let db = Db::memory().unwrap();
        db.execute(
            "CREATE TABLE _sutegi_migrations (version TEXT PRIMARY KEY)",
            &[],
        )
        .unwrap();
        db.migrate(&todos_schema()).unwrap();
        let names: Vec<String> = db
            .introspect()
            .unwrap()
            .into_iter()
            .map(|t| t.table)
            .collect();
        assert_eq!(names, vec!["todos".to_string()]);
    }
}
