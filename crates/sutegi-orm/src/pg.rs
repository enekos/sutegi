//! The pure-std **PostgreSQL** execution layer — sutegi's *multi-pod server*
//! store, backed by the [`sutegi_pg`] driver. Available with the `postgres`
//! feature.
//!
//! This is the cross-pod backend: many app replicas share one database and one
//! durable view of the data, where the [`crate::db::Db`] (SQLite) layer is
//! per-process. It implements the same [`Backend`] trait, so a repository
//! written against one runs on the other by changing only the type it holds.
//!
//! Reach for Postgres when you run more than one instance, need a shared
//! source of truth, or use the durable job queue; reach for SQLite when a
//! single node (or a local KV store) is enough.

use crate::backend::Backend;
use crate::value::{Dialect, TableSchema, Value, create_table_sql};
use std::cell::RefCell;
use std::fmt::{NumBuffer, Write as _};
use sutegi_json::Json;
use sutegi_pg::Config;

// Re-exported so transaction users and direct pool users don't need a separate
// `sutegi-pg` dependency.
pub use sutegi_pg::{Client, PgValue, Pool};

/// Translate the query builder's `?` placeholders into PostgreSQL's positional
/// `$1, $2, …` form.
///
/// A `?` is a placeholder only in plain SQL text: string literals (`'…'`,
/// with `''` and `E'\''` escapes), quoted identifiers, dollar-quoted bodies
/// (`$$…$$`, `$tag$…$tag$`) and `--` / nested `/* */` comments pass through
/// untouched. `??` is a literal `?`, for the jsonb operators `?`, `?|`, `?&`
/// (`doc ?? 'key'` → `doc ? 'key'`).
pub fn to_pg_placeholders(sql: &str) -> String {
    let b = sql.as_bytes();
    // `?` → `$n` grows the text by a byte or two per placeholder; a quarter
    // of headroom covers dense IN lists without a reallocation.
    let mut out = String::with_capacity(sql.len() + sql.len() / 4 + 8);
    let mut n = 0u32;
    let mut num = NumBuffer::new();
    // `sql[copied..i]` is pending verbatim text. Both ends only ever sit on
    // an ASCII byte (`?`) or the string's ends, so they are char boundaries.
    let mut copied = 0;
    let mut i = 0;
    loop {
        // Plain text is most of any statement: skip it with one table lookup
        // per byte, and branch only on the bytes that can start a token.
        i += b[i..]
            .iter()
            .position(|&c| STARTS_TOKEN[usize::from(c)])
            .unwrap_or(b.len() - i);
        let Some(&c) = b.get(i) else { break };
        i = match c {
            b'\'' => {
                let escapes =
                    i > 0 && matches!(b[i - 1], b'E' | b'e') && !(i > 1 && is_ident_byte(b[i - 2]));
                skip_quoted(b, i, b'\'', escapes)
            }
            b'"' => skip_quoted(b, i, b'"', false),
            b'-' if b.get(i + 1) == Some(&b'-') => b[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len(), |p| i + p + 1),
            b'/' if b.get(i + 1) == Some(&b'*') => skip_block_comment(b, i),
            b'$' if i == 0 || !is_ident_byte(b[i - 1]) => skip_dollar_quote(b, i),
            b'?' => {
                out.push_str(&sql[copied..i]);
                let next = if b.get(i + 1) == Some(&b'?') {
                    out.push('?');
                    i + 2
                } else {
                    n += 1;
                    out.push('$');
                    out.push_str(n.format_into(&mut num));
                    i + 1
                };
                copied = next;
                next
            }
            _ => i + 1,
        };
    }
    out.push_str(&sql[copied..]);
    out
}

/// Bytes [`to_pg_placeholders`] must look at: placeholders and the openers of
/// quoted text and comments.
const STARTS_TOKEN: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    let special = b"?'\"-/$";
    while i < special.len() {
        table[special[i] as usize] = true;
        i += 1;
    }
    table
};

/// A byte that continues an unquoted identifier (non-ASCII bytes included).
fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// The index just past the `quote`-delimited token opening at `start`. A
/// doubled quote is an escaped quote; with `backslash` (an `E''` string) so
/// is `\'`. Unterminated runs to the end.
fn skip_quoted(b: &[u8], start: usize, quote: u8, backslash: bool) -> usize {
    let mut i = start + 1;
    while let Some(&c) = b.get(i) {
        if backslash && c == b'\\' {
            i += 2;
        } else if c == quote {
            if b.get(i + 1) != Some(&quote) {
                return i + 1;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    b.len()
}

/// The index just past the (nestable) `/* … */` comment opening at `start`.
fn skip_block_comment(b: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < b.len() {
        match (b[i], b.get(i + 1)) {
            (b'/', Some(b'*')) => {
                depth += 1;
                i += 2;
            }
            (b'*', Some(b'/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    b.len()
}

/// At a `$` that starts a token: skip a whole `$tag$ … $tag$` body, or just
/// the `$` when it is not a dollar quote (`$1` is a positional parameter —
/// tags never start with a digit).
fn skip_dollar_quote(b: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    if b.get(j).is_some_and(u8::is_ascii_digit) {
        return start + 1;
    }
    while b.get(j).is_some_and(|&c| c != b'$' && is_ident_byte(c)) {
        j += 1;
    }
    if b.get(j) != Some(&b'$') {
        return start + 1;
    }
    let tag = &b[start..=j];
    b[j + 1..]
        .windows(tag.len())
        .position(|w| w == tag)
        .map_or(b.len(), |p| j + 1 + p + tag.len())
}

fn to_pg_value(v: &Value) -> PgValue {
    match v {
        Value::Null => PgValue::Null,
        Value::Int(i) => PgValue::Int(*i),
        Value::Real(r) => PgValue::Real(*r),
        Value::Text(s) => PgValue::Text(s.clone()),
        Value::Bool(b) => PgValue::Bool(*b),
        Value::Json(j) => PgValue::Json(j.to_string()),
        Value::Vector(vec) => PgValue::Vector(crate::value::vector_to_text(vec)),
    }
}

/// `INSERT … RETURNING pk` with `$n` placeholders — shared by [`Pg`] and [`Tx`].
fn insert_sql(
    table: &str,
    cols: &[(&str, Value)],
    pk: &str,
) -> Result<(String, Vec<PgValue>), String> {
    crate::builder::validate_write_idents(table, cols, &[pk])?;
    let names: Vec<&str> = cols.iter().map(|(n, _)| *n).collect();
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("${i}")).collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) RETURNING {}",
        table,
        names.join(", "),
        placeholders.join(", "),
        pk
    );
    Ok((sql, cols.iter().map(|(_, v)| to_pg_value(v)).collect()))
}

/// `INSERT … ON CONFLICT … DO UPDATE … RETURNING pk` — shared by [`Pg`] / [`Tx`].
fn upsert_sql(
    table: &str,
    cols: &[(&str, Value)],
    conflict: &str,
    pk: &str,
) -> Result<(String, Vec<PgValue>), String> {
    crate::builder::validate_write_idents(table, cols, &[conflict, pk])?;
    let names: Vec<&str> = cols.iter().map(|(n, _)| *n).collect();
    let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("${i}")).collect();
    let updates: Vec<String> = names
        .iter()
        .filter(|n| **n != conflict)
        .map(|n| format!("{n} = EXCLUDED.{n}"))
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ({}) DO UPDATE SET {} RETURNING {}",
        table,
        names.join(", "),
        placeholders.join(", "),
        conflict,
        updates.join(", "),
        pk
    );
    Ok((sql, cols.iter().map(|(_, v)| to_pg_value(v)).collect()))
}

/// Extract the `pk` column from a single-row `RETURNING` result.
fn pk_from_rows(rows: &[Json], pk: &str) -> i64 {
    rows.first()
        .and_then(|r| r.get(pk).and_then(Json::as_i64))
        .unwrap_or(0)
}

/// Map a Postgres `information_schema` type back to a [`ColType`].
fn pg_coltype(data_type: &str, udt_name: &str) -> crate::value::ColType {
    use crate::value::ColType;
    match data_type {
        "bigint" | "integer" | "smallint" => ColType::Integer,
        "double precision" | "real" | "numeric" => ColType::Real,
        "boolean" => ColType::Boolean,
        "jsonb" | "json" => ColType::Json,
        // pgvector surfaces as USER-DEFINED with udt_name `vector`. The declared
        // dimension lives in `atttypmod`, not information_schema — reflect it
        // back dimensionless (the diff compares storage, and a dim'd vs
        // dimensionless vector both render `vector*` — documented lossiness).
        _ if udt_name == "vector" => ColType::Vector { dim: None },
        _ => ColType::Text,
    }
}

/// Reflect every public user table out of Postgres over any [`Backend`]
/// (a [`Pg`] pool or a [`Tx`]). Uses `information_schema` + `pg_index`; the
/// framework's `_sutegi_migrations` ledger is excluded.
fn introspect_pg(exec: &dyn Backend) -> Result<Vec<TableSchema>, String> {
    use crate::value::{Column, FkAction, ForeignKey, Index, parse_default_literal};

    let s = |j: &Json, k: &str| j.get(k).and_then(Json::as_str).unwrap_or("").to_string();
    let b = |j: &Json, k: &str| j.get(k).and_then(Json::as_bool).unwrap_or(false);

    let tables = exec.query(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
         AND table_name NOT LIKE '\\_sutegi\\_%' ORDER BY table_name",
        &[],
    )?;

    let mut out = Vec::new();
    for t in &tables {
        let table = s(t, "table_name");
        let mut schema = TableSchema::new(table.clone());

        // Primary-key columns for this table.
        let pk_rows = exec.query(
            "SELECT kcu.column_name AS col FROM information_schema.table_constraints tc \
             JOIN information_schema.key_column_usage kcu \
               ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema \
             WHERE tc.table_schema = 'public' AND tc.table_name = ? \
               AND tc.constraint_type = 'PRIMARY KEY'",
            &[Value::Text(table.clone())],
        )?;
        let pks: Vec<String> = pk_rows.iter().map(|r| s(r, "col")).collect();

        let cols = exec.query(
            "SELECT column_name, data_type, udt_name, is_nullable, column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = ? ORDER BY ordinal_position",
            &[Value::Text(table.clone())],
        )?;
        for c in &cols {
            let name = s(c, "column_name");
            let mut col = Column::new(
                name.clone(),
                pg_coltype(&s(c, "data_type"), &s(c, "udt_name")),
            );
            let is_pk = pks.contains(&name);
            if s(c, "is_nullable") == "YES" && !is_pk {
                col = col.nullable();
            }
            if is_pk {
                col = col.primary();
            }
            if let Some(d) = c.get("column_default").and_then(Json::as_str)
                && let Some(v) = parse_default_literal(d)
            {
                col = col.default(v);
            }
            schema.columns.push(col);
        }

        // Foreign keys with their delete rule.
        let fks = exec.query(
            "SELECT kcu.column_name AS col, ccu.table_name AS ref_table, \
                    ccu.column_name AS ref_col, rc.delete_rule AS del \
             FROM information_schema.table_constraints tc \
             JOIN information_schema.key_column_usage kcu \
               ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema \
             JOIN information_schema.constraint_column_usage ccu \
               ON tc.constraint_name = ccu.constraint_name AND tc.table_schema = ccu.table_schema \
             JOIN information_schema.referential_constraints rc \
               ON tc.constraint_name = rc.constraint_name \
             WHERE tc.table_schema = 'public' AND tc.table_name = ? \
               AND tc.constraint_type = 'FOREIGN KEY'",
            &[Value::Text(table.clone())],
        )?;
        for fk in &fks {
            schema.foreign_keys.push(ForeignKey {
                column: s(fk, "col"),
                ref_table: s(fk, "ref_table"),
                ref_column: s(fk, "ref_col"),
                on_delete: FkAction::from_sql(&s(fk, "del")),
            });
        }

        // Indexes + uniques. Group multi-column indexes by name; a unique
        // single-column index that isn't ours (`idx_*`) is a column-level
        // UNIQUE (Postgres names it `<table>_<col>_key`) — fold it back.
        let idx_rows = exec.query(
            "SELECT i.relname AS index_name, ix.indisunique AS is_unique, \
                    ix.indisprimary AS is_primary, a.attname AS column_name \
             FROM pg_index ix \
             JOIN pg_class i ON i.oid = ix.indexrelid \
             JOIN pg_class t ON t.oid = ix.indrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             JOIN unnest(ix.indkey) WITH ORDINALITY AS k(attnum, ord) ON true \
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum \
             WHERE t.relname = ? AND n.nspname = 'public' ORDER BY i.relname, k.ord",
            &[Value::Text(table.clone())],
        )?;
        // Preserve first-seen order of index names.
        let mut order: Vec<String> = Vec::new();
        let mut grouped: std::collections::HashMap<String, (bool, bool, Vec<String>)> =
            std::collections::HashMap::new();
        for r in &idx_rows {
            let name = s(r, "index_name");
            let entry = grouped
                .entry(name.clone())
                .or_insert_with(|| (b(r, "is_unique"), b(r, "is_primary"), Vec::new()));
            entry.2.push(s(r, "column_name"));
            if !order.contains(&name) {
                order.push(name);
            }
        }
        for name in order {
            let (unique, primary, columns) = &grouped[&name];
            if *primary {
                continue;
            }
            if *unique && columns.len() == 1 && !name.starts_with("idx_") {
                if let Some(col) = schema.columns.iter_mut().find(|c| c.name == columns[0]) {
                    col.unique = true;
                }
                continue;
            }
            schema.indexes.push(Index {
                name,
                columns: columns.clone(),
                unique: *unique,
            });
        }

        out.push(schema.normalized());
    }
    Ok(out)
}

/// A PostgreSQL-backed handle, cloneable and shareable across threads (it holds
/// a connection [`Pool`]).
#[derive(Clone)]
pub struct Pg {
    pool: Pool,
}

impl Pg {
    /// Wrap an existing connection pool.
    pub fn new(pool: Pool) -> Pg {
        Pg { pool }
    }

    /// Connect using a `postgres://…` URL with a pool of `max_size`.
    pub fn connect(url: &str, max_size: usize) -> Result<Pg, String> {
        Ok(Pg {
            pool: Pool::new(Config::from_url(url)?, max_size),
        })
    }

    /// Build from `DATABASE_URL`/`PG*` environment variables.
    pub fn from_env(max_size: usize) -> Result<Pg, String> {
        Ok(Pg {
            pool: Pool::from_env(max_size)?,
        })
    }

    /// The underlying pool, for queue drivers and advanced use.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Run `f` inside a single-connection transaction: `BEGIN`, then `COMMIT`
    /// on `Ok` or `ROLLBACK` on `Err`. An `Ok` from a transaction the server
    /// already aborted (a statement failed and `f` swallowed the error) is
    /// an error: the server rolls back instead of committing. The closure receives a [`Tx`], which is
    /// a [`Backend`] pinned to one connection — so the query builder + `Model`
    /// surface all run inside the transaction (unlike a raw `Client`).
    pub fn transaction<T>(&self, f: impl FnOnce(&Tx) -> Result<T, String>) -> Result<T, String> {
        self.transaction_begin("BEGIN", f)
    }

    /// [`transaction`](Pg::transaction) at an explicit isolation level
    /// (`BEGIN ISOLATION LEVEL …`).
    pub fn transaction_with<T>(
        &self,
        isolation: crate::backend::Isolation,
        f: impl FnOnce(&Tx) -> Result<T, String>,
    ) -> Result<T, String> {
        use crate::backend::Isolation;
        let begin = match isolation {
            Isolation::ReadCommitted => "BEGIN ISOLATION LEVEL READ COMMITTED",
            Isolation::RepeatableRead => "BEGIN ISOLATION LEVEL REPEATABLE READ",
            Isolation::Serializable => "BEGIN ISOLATION LEVEL SERIALIZABLE",
        };
        self.transaction_begin(begin, f)
    }

    fn transaction_begin<T>(
        &self,
        begin: &str,
        f: impl FnOnce(&Tx) -> Result<T, String>,
    ) -> Result<T, String> {
        self.pool.with(|client| {
            client.batch(begin)?;
            let tx = Tx {
                client: RefCell::new(client),
            };
            match f(&tx) {
                Ok(value) => {
                    tx.client.borrow_mut().commit()?;
                    Ok(value)
                }
                Err(e) => {
                    let _ = tx.client.borrow_mut().batch("ROLLBACK");
                    Err(e)
                }
            }
        })
    }
}

impl Backend for Pg {
    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Json>, String> {
        crate::trace::statement("postgresql", sql, || {
            let bound: Vec<PgValue> = params.iter().map(to_pg_value).collect();
            self.pool.query(&to_pg_placeholders(sql), &bound)
        })
    }

    fn execute(&self, sql: &str, params: &[Value]) -> Result<usize, String> {
        crate::trace::statement("postgresql", sql, || {
            let bound: Vec<PgValue> = params.iter().map(to_pg_value).collect();
            self.pool
                .execute(&to_pg_placeholders(sql), &bound)
                .map(|n| n as usize)
        })
    }

    fn insert(&self, table: &str, cols: &[(&str, Value)], pk: &str) -> Result<i64, String> {
        crate::trace::write("postgresql", "INSERT", table, || {
            let (sql, bound) = insert_sql(table, cols, pk)?;
            Ok(pk_from_rows(&self.pool.query(&sql, &bound)?, pk))
        })
    }

    fn upsert(
        &self,
        table: &str,
        cols: &[(&str, Value)],
        conflict: &str,
        pk: &str,
    ) -> Result<i64, String> {
        crate::trace::write("postgresql", "UPSERT", table, || {
            let (sql, bound) = upsert_sql(table, cols, conflict, pk)?;
            Ok(pk_from_rows(&self.pool.query(&sql, &bound)?, pk))
        })
    }

    fn migrate(&self, schema: &TableSchema) -> Result<(), String> {
        self.pool
            .batch(&create_table_sql(schema, Dialect::Postgres))
    }

    fn introspect(&self) -> Result<Vec<TableSchema>, String> {
        introspect_pg(self)
    }

    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn capabilities(&self) -> crate::backend::BackendCaps {
        pg_caps()
    }

    /// Session-scoped `pg_try_advisory_lock` on a **dedicated** connection —
    /// not a pooled one, so a long-held lock can't starve the pool, and the
    /// server releasing session locks when the session dies makes
    /// crash-release automatic: dropping the guard *is* the release.
    fn try_lock(&self, name: &str) -> Result<Option<crate::backend::LockGuard>, String> {
        let mut client = Client::connect(self.pool.config())?;
        if advisory_lock(
            &mut client,
            "SELECT pg_try_advisory_lock($1) AS locked",
            name,
        )? {
            Ok(Some(crate::backend::LockGuard::new(name, Box::new(client))))
        } else {
            Ok(None) // dropping the client closes the session
        }
    }

    /// Server-side blocking wait: `pg_advisory_lock` under `lock_timeout`
    /// instead of the default client-side polling (which would redial per
    /// attempt on this backend). The dedicated connection's I/O timeout is
    /// raised past `timeout`, so the server's answer — acquired, or a lock
    /// timeout reported as `Ok(None)` — always arrives before the client
    /// would give up on the socket.
    fn lock(
        &self,
        name: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<crate::backend::LockGuard>, String> {
        if timeout.is_zero() {
            return self.try_lock(name);
        }
        let mut cfg = self.pool.config().clone();
        cfg.timeout = cfg
            .timeout
            .map(|io| io.max(timeout.saturating_add(LOCK_IO_SLACK)));
        let mut client = Client::connect(&cfg)?;
        let ms = timeout.as_millis().clamp(1, i32::MAX as u128);
        client.batch(&format!("SET lock_timeout = {ms}"))?;
        let key = crate::backend::lock_key(name);
        // pg_advisory_lock returns void — the statement *succeeding* is the
        // acquisition; the timeout firing while queued is the miss.
        match client.query(
            "SELECT pg_advisory_lock($1)",
            &[sutegi_pg::PgValue::Int(key)],
        ) {
            Ok(_) => {
                // The session lives on inside the guard; don't let the
                // acquisition timeout bound the holder's later statements.
                client.batch("SET lock_timeout = 0")?;
                Ok(Some(crate::backend::LockGuard::new(name, Box::new(client))))
            }
            // 55P03 = lock_not_available: lock_timeout fired while queued
            // behind the current holder.
            Err(e) if e.contains("55P03") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Bulk insert over wire-native `COPY … FROM STDIN` (text format) — one
    /// round-trip for the whole batch instead of one statement per chunk.
    fn insert_many(
        &self,
        table: &str,
        cols: &[&str],
        rows: &[Vec<Value>],
    ) -> Result<usize, String> {
        crate::backend::check_bulk_shape(table, cols, rows)?;
        if rows.is_empty() {
            return Ok(0);
        }
        let sql = format!("COPY {} ({}) FROM STDIN", table, cols.join(", "));
        let mut data = String::new();
        for row in rows {
            for (i, v) in row.iter().enumerate() {
                if i > 0 {
                    data.push('\t');
                }
                copy_text(v, &mut data);
            }
            data.push('\n');
        }
        self.pool
            .with(|client| client.copy_in(&sql, data.as_bytes()))
            .map(|n| n as usize)
    }
}

/// Headroom between a [`Pg::lock`] wait and its connection's I/O timeout, for
/// the server's lock-timeout answer to travel back.
const LOCK_IO_SLACK: std::time::Duration = std::time::Duration::from_secs(5);

/// Render one [`Value`] in COPY text format: `\N` for NULL, `t`/`f` booleans,
/// and `\\ \t \n \r` escaped inside text so field/row delimiters survive.
fn copy_text(v: &Value, out: &mut String) {
    let escape_into = |s: &str, out: &mut String| {
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                _ => out.push(c),
            }
        }
    };
    match v {
        Value::Null => out.push_str("\\N"),
        Value::Int(i) => out.push_str(i.format_into(&mut NumBuffer::new())),
        Value::Real(r) => {
            let _ = write!(out, "{r}"); // fmt::Write for String is infallible
        }
        Value::Bool(b) => out.push(if *b { 't' } else { 'f' }),
        Value::Text(s) => escape_into(s, out),
        Value::Json(j) => escape_into(&j.to_string(), out),
        Value::Vector(vec) => escape_into(&crate::value::vector_to_text(vec), out),
    }
}

/// Run one `pg_try_advisory_*` statement for
/// [`crate::backend::lock_key`]`(name)` and read back its boolean.
fn advisory_lock(client: &mut Client, sql: &str, name: &str) -> Result<bool, String> {
    let key = crate::backend::lock_key(name);
    let rows = client.query(sql, &[sutegi_pg::PgValue::Int(key)])?;
    Ok(rows
        .first()
        .and_then(|r| r.get("locked"))
        .and_then(Json::as_bool)
        .unwrap_or(false))
}

/// What the Postgres backend has actually shipped — shared by [`Pg`] and
/// [`Tx`]. Bits flip here as feature milestones land.
fn pg_caps() -> crate::backend::BackendCaps {
    crate::backend::BackendCaps {
        advisory_locks: crate::backend::CapScope::Cluster,
        row_locks: true,
        skip_locked: true,
        isolation_levels: true,
        returning_dml: true,
        bulk_copy: true,
        json_path: true,
        json_contains: true,
        fts: true,
        listen_notify: true,
        vector: true,
        live_queries: crate::backend::CapScope::Cluster,
        ..crate::backend::BackendCaps::none("postgres")
    }
}

impl crate::backend::Transactional for Pg {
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

/// A transaction handle: a [`Backend`] pinned to a single pooled connection for
/// the duration of a [`Pg::transaction`] closure. Uses interior mutability
/// because the trait takes `&self` while the underlying [`Client`] needs
/// `&mut`.
pub struct Tx<'a> {
    client: RefCell<&'a mut Client>,
}

impl Backend for Tx<'_> {
    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Json>, String> {
        crate::trace::statement("postgresql", sql, || {
            let bound: Vec<PgValue> = params.iter().map(to_pg_value).collect();
            self.client
                .borrow_mut()
                .query(&to_pg_placeholders(sql), &bound)
        })
    }

    fn execute(&self, sql: &str, params: &[Value]) -> Result<usize, String> {
        crate::trace::statement("postgresql", sql, || {
            let bound: Vec<PgValue> = params.iter().map(to_pg_value).collect();
            self.client
                .borrow_mut()
                .execute(&to_pg_placeholders(sql), &bound)
                .map(|n| n as usize)
        })
    }

    fn insert(&self, table: &str, cols: &[(&str, Value)], pk: &str) -> Result<i64, String> {
        crate::trace::write("postgresql", "INSERT", table, || {
            let (sql, bound) = insert_sql(table, cols, pk)?;
            Ok(pk_from_rows(
                &self.client.borrow_mut().query(&sql, &bound)?,
                pk,
            ))
        })
    }

    fn upsert(
        &self,
        table: &str,
        cols: &[(&str, Value)],
        conflict: &str,
        pk: &str,
    ) -> Result<i64, String> {
        crate::trace::write("postgresql", "UPSERT", table, || {
            let (sql, bound) = upsert_sql(table, cols, conflict, pk)?;
            Ok(pk_from_rows(
                &self.client.borrow_mut().query(&sql, &bound)?,
                pk,
            ))
        })
    }

    fn migrate(&self, schema: &TableSchema) -> Result<(), String> {
        self.client
            .borrow_mut()
            .batch(&create_table_sql(schema, Dialect::Postgres))
    }

    fn introspect(&self) -> Result<Vec<TableSchema>, String> {
        introspect_pg(self)
    }

    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn capabilities(&self) -> crate::backend::BackendCaps {
        pg_caps()
    }

    /// Transaction-scoped: `pg_try_advisory_xact_lock` on the transaction's
    /// own connection. The lock releases at COMMIT/ROLLBACK — **not** when the
    /// guard drops — so it composes with `transact` retries without a
    /// dangling hold.
    fn try_lock(&self, name: &str) -> Result<Option<crate::backend::LockGuard>, String> {
        let locked = advisory_lock(
            &mut self.client.borrow_mut(),
            "SELECT pg_try_advisory_xact_lock($1) AS locked",
            name,
        )?;
        Ok(locked.then(|| crate::backend::LockGuard::new(name, Box::new(()))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{ColType, Column};

    #[test]
    fn pg_capabilities_advertise_shipped_features_only() {
        let caps = pg_caps();
        assert_eq!(caps.backend, "postgres");
        assert!(caps.listen_notify);
        assert!(caps.vector);
        assert_eq!(caps.advisory_locks, crate::backend::CapScope::Cluster);
        assert!(caps.row_locks && caps.skip_locked && caps.isolation_levels);
        assert!(caps.returning_dml && caps.bulk_copy);
        assert!(caps.json_path && caps.json_contains && caps.fts);
        assert_eq!(caps.live_queries, crate::backend::CapScope::Cluster);
    }

    #[test]
    fn placeholder_translation() {
        assert_eq!(
            to_pg_placeholders("SELECT * FROM t WHERE a = ? AND b = ?"),
            "SELECT * FROM t WHERE a = $1 AND b = $2"
        );
        // `?` inside a string literal is preserved.
        assert_eq!(
            to_pg_placeholders("SELECT '? literal' FROM t WHERE a = ?"),
            "SELECT '? literal' FROM t WHERE a = $1"
        );
    }

    #[test]
    fn placeholder_translation_skips_quoted_and_commented_text() {
        // `??` is a literal `?`: the jsonb key-exists operators.
        assert_eq!(
            to_pg_placeholders("SELECT * FROM t WHERE doc ?? ? AND doc ??| ?"),
            "SELECT * FROM t WHERE doc ? $1 AND doc ?| $2"
        );
        // Doubled quotes inside a literal don't end it.
        assert_eq!(
            to_pg_placeholders("SELECT 'it''s ?' AS a WHERE b = ?"),
            "SELECT 'it''s ?' AS a WHERE b = $1"
        );
        // E'' strings: a backslash-escaped quote doesn't end the literal.
        assert_eq!(
            to_pg_placeholders(r"SELECT E'\'?' AS a, e'x\\' AS b WHERE c = ?"),
            r"SELECT E'\'?' AS a, e'x\\' AS b WHERE c = $1"
        );
        // Quoted identifiers, comments and dollar quotes are opaque.
        assert_eq!(
            to_pg_placeholders(
                "SELECT \"a?\" -- why?\n FROM t /* a /* nested? */ ? */ WHERE x = ? \
                 AND y = $$ ? $$ AND z = $tag$ it's ? $tag$ AND w = $1x"
            ),
            "SELECT \"a?\" -- why?\n FROM t /* a /* nested? */ ? */ WHERE x = $1 \
             AND y = $$ ? $$ AND z = $tag$ it's ? $tag$ AND w = $1x"
        );
    }

    #[test]
    fn pg_ddl_uses_identity_and_double() {
        let schema = TableSchema::new("todos")
            .column(Column::new("id", ColType::Integer).primary())
            .column(Column::new("title", ColType::Text))
            .column(Column::new("score", ColType::Real).nullable());
        let sql = create_table_sql(&schema, Dialect::Postgres);
        assert!(sql.contains("id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY"));
        assert!(sql.contains("title TEXT NOT NULL"));
        assert!(sql.contains("score DOUBLE PRECISION"));
        assert!(!sql.contains("score DOUBLE PRECISION NOT NULL"));
    }

    #[test]
    fn pg_ddl_maps_json_and_vector() {
        let schema = TableSchema::new("docs")
            .column(Column::new("meta", ColType::Json))
            .column(Column::new("embedding", ColType::Vector { dim: Some(384) }).nullable())
            .column(Column::new("loose", ColType::Vector { dim: None }).nullable());
        let sql = create_table_sql(&schema, Dialect::Postgres);
        assert!(sql.contains("meta JSONB NOT NULL"));
        assert!(sql.contains("embedding vector(384)"));
        assert!(sql.contains("loose vector"));
        assert!(!sql.contains("loose vector("));
    }

    #[test]
    fn insert_and_upsert_sql_shapes() {
        let (isql, ib) = insert_sql(
            "t",
            &[("a", Value::Int(1)), ("b", Value::Text("x".into()))],
            "id",
        )
        .unwrap();
        assert_eq!(isql, "INSERT INTO t (a, b) VALUES ($1, $2) RETURNING id");
        assert_eq!(ib.len(), 2);

        let (usql, _) = upsert_sql(
            "t",
            &[("id", Value::Int(1)), ("b", Value::Text("x".into()))],
            "id",
            "id",
        )
        .unwrap();
        assert_eq!(
            usql,
            "INSERT INTO t (id, b) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET b = EXCLUDED.b RETURNING id"
        );
    }
}
