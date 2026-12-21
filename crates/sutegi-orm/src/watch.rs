//! Reactive queries: `watch(query)` → an initial result set plus **pushed
//! diffs** whenever the underlying data changes.
//!
//! ```ignore
//! let watcher = Watcher::postgres(&pg)?;                  // one per process
//! let sub = watcher.watch(QueryBuilder::table("todos"), "id")?;
//! for row in sub.rows() { /* initial result */ }
//! while let Some(change) = sub.recv_timeout(dur) {        // pushed diffs
//!     hub.broadcast("todos:lobby", change.to_json());     // → channels
//! }
//! ```
//!
//! Change detection is two-sided (`capabilities().live_queries`):
//! **Postgres = cluster** — a statement-level trigger per watched table
//! `pg_notify`s a shared channel, received on a dedicated [`Listener`]
//! session, so *any pod's* committed write wakes *every pod's* watchers. If
//! that session drops, a pump thread reconnects with backoff and requeries
//! every watch, so writes made during the outage still arrive.
//! **SQLite = process** — connection hooks on every pooled connection note
//! the tables each transaction writes and report them once it **commits**
//! (rolled-back writes never report; whole-table `DELETE`s are seen too).
//! Writes from other processes on the same file are invisible (believe the
//! capability). A connection checked out across the instant of attach picks
//! the hooks up on its next checkout — attach the watcher before serving
//! traffic.
//!
//! Invalidation is **table-coarse requery-diff** (v1): on a change to a
//! watched table (debounced, coalesced), each watcher re-runs its query and
//! diffs by pk — new pk → `added`, gone → `removed`, same pk with different
//! row → `updated`. A write that doesn't move the watched result emits
//! nothing. Row-level trigger payloads are the v2 escape hatch if requery
//! cost ever bites.
//!
//! Delivery is **latest-wins**: a subscription holds at most one pending
//! result, so a slow reader never queues unbounded diffs. Its next
//! [`Change`] is the net diff from what it last received to the newest
//! result — intermediate states it never read are folded away.
//!
//! [`Listener`]: sutegi_pg::Listener

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::backend::Backend;
use crate::builder::QueryBuilder;
use sutegi_json::Json;

/// One pushed diff for a watched query.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// The watched table the change came from, as the query names it.
    pub table: String,
    /// Rows whose pk newly entered the result.
    pub added: Vec<Json>,
    /// Rows whose pk stayed but whose content changed.
    pub updated: Vec<Json>,
    /// Rows (as last seen) whose pk left the result.
    pub removed: Vec<Json>,
}

impl Change {
    /// The wire form: `{table, added, updated, removed}` — ready to
    /// broadcast on a channel topic.
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("table", Json::str(self.table.clone())),
            ("added", Json::arr(self.added.clone())),
            ("updated", Json::arr(self.updated.clone())),
            ("removed", Json::arr(self.removed.clone())),
        ])
    }
}

/// Bursts within this window coalesce into one requery.
const DEBOUNCE: Duration = Duration::from_millis(25);

/// Distinct dirty tables held between rounds; past it the round requeries
/// every watch instead of growing the set.
const MAX_DIRTY: usize = 1024;

/// Every lock in this module guards state that stays valid whatever a
/// panicking holder was doing (sets of names, snapshots, flags), so poison
/// is recovered rather than propagated into readers and hooks.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The routing key for a table name: the unqualified name, ASCII
/// lower-cased. Both engines fold unquoted identifiers (Postgres reports
/// the folded `TG_TABLE_NAME`; SQLite names are case-insensitive) and the
/// builder never quotes, so `Todos`, `todos` and `public.todos` are one
/// table.
fn watch_key(table: &str) -> String {
    table
        .rsplit('.')
        .next()
        .unwrap_or(table)
        .to_ascii_lowercase()
}

type Snapshot = HashMap<i64, Json>;

/// A subscription's latest-wins mailbox: the newest published result and the
/// result its reader last received. The pending change is their diff, so
/// the mailbox is bounded by two snapshots however far the reader lags.
struct Slot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

struct SlotState {
    /// The newest result the worker published.
    latest: Snapshot,
    /// What the reader has been handed (initial rows, then each change).
    delivered: Snapshot,
    /// The watcher is gone: no further publishes.
    closed: bool,
}

impl Slot {
    fn new(initial: Snapshot) -> Slot {
        Slot {
            state: Mutex::new(SlotState {
                latest: initial.clone(),
                delivered: initial,
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Replace the pending result; wakes the reader only if it moved.
    fn publish(&self, next: Snapshot) {
        let mut st = lock(&self.state);
        if st.latest != next {
            st.latest = next;
            self.ready.notify_all();
        }
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.ready.notify_all();
    }
}

/// A registered watched query. Immutable apart from its [`Slot`], so the
/// worker requeries from a cloned `Arc` without holding the registry lock.
struct Sub {
    /// The table as the query names it (reported in [`Change::table`]).
    table: String,
    /// [`watch_key`] of `table`.
    key: String,
    qb: QueryBuilder,
    pk: String,
    slot: Slot,
}

/// Shared watcher state — non-generic so [`Subscription`] can hold it
/// without knowing the backend.
struct Registry {
    subs: Mutex<HashMap<u64, Arc<Sub>>>,
    next_id: AtomicU64,
    /// Watcher cap: `watch()` errors past it (requery cost is per-watcher).
    max_subs: usize,
}

/// The change feed between the detectors (SQLite hooks, the Postgres pump)
/// and the worker: a coalescing set of dirty tables, so a burst of writes
/// costs one entry per table rather than one queued message per write.
#[derive(Default)]
struct Feed {
    state: Mutex<Dirty>,
    wake: Condvar,
}

#[derive(Default)]
struct Dirty {
    tables: HashSet<String>,
    /// Newly registered subscriptions to requery once: a write that
    /// committed between their initial query and registration had no
    /// subscription to wake.
    subs: HashSet<u64>,
    /// Requery every watch (after a Postgres reconnect, or set overflow).
    resync: bool,
    shutdown: bool,
}

/// One worker round's work.
struct Batch {
    tables: HashSet<String>,
    subs: HashSet<u64>,
    resync: bool,
}

impl Feed {
    fn changed(&self, table: &str) {
        let mut d = lock(&self.state);
        if d.tables.len() < MAX_DIRTY {
            d.tables.insert(watch_key(table));
        } else {
            d.resync = true;
        }
        self.wake.notify_one();
    }

    /// Requery one subscription in the next round.
    fn recheck(&self, id: u64) {
        let mut d = lock(&self.state);
        if d.subs.len() < MAX_DIRTY {
            d.subs.insert(id);
        } else {
            d.resync = true;
        }
        self.wake.notify_one();
    }

    #[cfg(feature = "postgres")]
    fn resync(&self) {
        lock(&self.state).resync = true;
        self.wake.notify_one();
    }

    fn shutdown(&self) {
        lock(&self.state).shutdown = true;
        self.wake.notify_one();
    }

    /// Block for the first signal, let the burst settle for [`DEBOUNCE`],
    /// then take everything dirty. `None` once shut down.
    fn next_batch(&self) -> Option<Batch> {
        let mut d = lock(&self.state);
        while d.tables.is_empty() && d.subs.is_empty() && !d.resync && !d.shutdown {
            d = self.wake.wait(d).unwrap_or_else(PoisonError::into_inner);
        }
        let deadline = Instant::now() + DEBOUNCE;
        loop {
            if d.shutdown {
                return None;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            d = self
                .wake
                .wait_timeout(d, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        Some(Batch {
            tables: std::mem::take(&mut d.tables),
            subs: std::mem::take(&mut d.subs),
            resync: std::mem::take(&mut d.resync),
        })
    }
}

/// Idempotently make sure change detection covers a table (Postgres installs
/// the notify trigger; SQLite needs nothing per-table).
type EnsureTable<B> = Box<dyn Fn(&B, &str) -> Result<(), String> + Send + Sync>;

/// The change-feed fan-out for one backend handle. One per process is the
/// intended shape; every watched query is a [`Subscription`] on it.
pub struct Watcher<B: Backend + Clone + Send + Sync + 'static> {
    backend: B,
    registry: Arc<Registry>,
    feed: Arc<Feed>,
    ensure_table: EnsureTable<B>,
    /// Stops the Postgres LISTEN pump on drop.
    stop_pump: Option<Box<dyn Fn() + Send + Sync>>,
}

/// A live watched query: the initial rows plus a stream of [`Change`]s.
/// Dropping it unregisters the watch.
pub struct Subscription {
    id: u64,
    registry: Arc<Registry>,
    sub: Arc<Sub>,
    rows: Vec<Json>,
}

impl Subscription {
    /// The query's result at watch time.
    pub fn rows(&self) -> &[Json] {
        &self.rows
    }

    /// Wait up to `timeout` for the next change; `None` on timeout or if the
    /// watcher is gone.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Change> {
        self.next_change(Some(timeout))
    }

    /// Non-blocking poll for the next change.
    pub fn try_recv(&self) -> Option<Change> {
        self.next_change(None)
    }

    /// The net diff from what this reader last received to the newest
    /// result, waiting up to `wait` for one to appear.
    fn next_change(&self, wait: Option<Duration>) -> Option<Change> {
        let slot = &self.sub.slot;
        let deadline = wait.and_then(|w| Instant::now().checked_add(w));
        let mut st = lock(&slot.state);
        loop {
            if let Some(change) = diff(&self.sub.table, &st.delivered, &st.latest) {
                st.delivered = st.latest.clone();
                return Some(change);
            }
            if st.closed {
                return None;
            }
            st = match (wait, deadline) {
                (None, _) => return None,
                // A timeout too large to represent waits indefinitely.
                (Some(_), None) => slot.ready.wait(st).unwrap_or_else(PoisonError::into_inner),
                (Some(_), Some(deadline)) => {
                    let left = deadline.checked_duration_since(Instant::now())?;
                    slot.ready
                        .wait_timeout(st, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.registry.subs).remove(&self.id);
    }
}

impl<B: Backend + Clone + Send + Sync + 'static> Watcher<B> {
    /// Assemble a watcher around a change feed: spawn the worker thread that
    /// drains `feed` and requery-diffs affected subscriptions.
    fn assemble(
        backend: B,
        feed: Arc<Feed>,
        ensure_table: EnsureTable<B>,
        stop_pump: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Result<Watcher<B>, String> {
        let registry = Arc::new(Registry {
            subs: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            max_subs: 1024,
        });
        let (worker_registry, worker_feed) = (registry.clone(), feed.clone());
        let worker_backend = backend.clone();
        // Detached on purpose: it ends on the feed's shutdown flag, and
        // joining it from `drop` could deadlock against a pooled connection
        // the dropping thread itself holds (a requery waiting on checkout).
        std::thread::Builder::new()
            .name("sutegi-watch".into())
            .spawn(move || worker(worker_backend, worker_registry, worker_feed))
            .map_err(|e| format!("watch: spawn worker: {e}"))?;
        Ok(Watcher {
            backend,
            registry,
            feed,
            ensure_table,
            stop_pump,
        })
    }

    /// Watch a query: returns its current rows plus a [`Change`] stream.
    /// `pk` names the primary-key column the diff keys on — it must be part
    /// of the selected columns.
    pub fn watch(&self, qb: QueryBuilder, pk: &str) -> Result<Subscription, String> {
        let table = qb.table_name().to_string();
        (self.ensure_table)(&self.backend, &table)?;
        if lock(&self.registry.subs).len() >= self.registry.max_subs {
            return Err(format!(
                "watch: watcher cap reached ({} live subscriptions)",
                self.registry.max_subs
            ));
        }
        let rows = self.backend.select(&qb)?;
        let snapshot = snapshot_of(&rows, pk)?;
        let id = self.registry.next_id.fetch_add(1, Ordering::Relaxed);
        let sub = Arc::new(Sub {
            key: watch_key(&table),
            table,
            qb,
            pk: pk.to_string(),
            slot: Slot::new(snapshot),
        });
        lock(&self.registry.subs).insert(id, sub.clone());
        // The initial query ran before registration, so a write committed in
        // between woke no one. Requery once from the worker, which serializes
        // it with every later round.
        self.feed.recheck(id);
        Ok(Subscription {
            id,
            registry: self.registry.clone(),
            sub,
            rows,
        })
    }
}

impl<B: Backend + Clone + Send + Sync + 'static> Drop for Watcher<B> {
    fn drop(&mut self) {
        self.feed.shutdown();
        if let Some(stop) = &self.stop_pump {
            stop();
        }
    }
}

/// Key `rows` by their pk column. A row without the pk is an error — the
/// diff cannot key on it (select the pk column in a watched query).
fn snapshot_of(rows: &[Json], pk: &str) -> Result<Snapshot, String> {
    rows.iter()
        .map(|r| {
            r.get(pk)
                .and_then(Json::as_i64)
                .map(|id| (id, r.clone()))
                .ok_or_else(|| format!("watch: row is missing pk column {pk:?}"))
        })
        .collect()
}

/// The requery-diff worker: take each debounced batch, re-run the affected
/// queries and publish their results. The registry lock is held only to
/// pick the affected subscriptions — never across a query — so `watch()`
/// and subscription drops don't wait on requeries. Ends on shutdown,
/// closing every mailbox.
fn worker<B: Backend>(backend: B, registry: Arc<Registry>, feed: Arc<Feed>) {
    while let Some(batch) = feed.next_batch() {
        let due: Vec<Arc<Sub>> = lock(&registry.subs)
            .iter()
            .filter(|(id, s)| {
                batch.resync || batch.tables.contains(&s.key) || batch.subs.contains(id)
            })
            .map(|(_, s)| s.clone())
            .collect();
        for sub in due {
            // A failed requery skips this round rather than killing the
            // watch — the next change retries.
            let Ok(rows) = backend.select(&sub.qb) else {
                continue;
            };
            let Ok(next) = snapshot_of(&rows, &sub.pk) else {
                continue;
            };
            sub.slot.publish(next);
        }
    }
    for sub in lock(&registry.subs).values() {
        sub.slot.close();
    }
}

/// Diff two snapshots by pk; `None` when nothing moved.
fn diff(table: &str, prev: &Snapshot, next: &Snapshot) -> Option<Change> {
    let mut change = Change {
        table: table.to_string(),
        added: Vec::new(),
        updated: Vec::new(),
        removed: Vec::new(),
    };
    for (id, row) in next {
        match prev.get(id) {
            None => change.added.push(row.clone()),
            Some(old) if old != row => change.updated.push(row.clone()),
            Some(_) => {}
        }
    }
    for (id, row) in prev {
        if !next.contains_key(id) {
            change.removed.push(row.clone());
        }
    }
    if change.added.is_empty() && change.updated.is_empty() && change.removed.is_empty() {
        None
    } else {
        Some(change)
    }
}

#[cfg(feature = "sqlite")]
impl Watcher<crate::db::Db> {
    /// Watch through the SQLite backend: commit-time hooks on every pooled
    /// connection feed the worker. Process scope — see the module docs.
    ///
    /// # Panics
    ///
    /// If the OS refuses to spawn the worker thread (as `thread::spawn`).
    pub fn sqlite(db: &crate::db::Db) -> Watcher<crate::db::Db> {
        let feed = Arc::new(Feed::default());
        let hook_feed = feed.clone();
        db.set_change_hook(Arc::new(move |table: &str| hook_feed.changed(table)));
        Watcher::assemble(db.clone(), feed, Box::new(|_, _| Ok(())), None)
            .expect("spawn the watch worker thread")
    }
}

/// Reconnect backoff for the Postgres LISTEN pump.
#[cfg(feature = "postgres")]
const PUMP_BACKOFF_MIN: Duration = Duration::from_millis(100);
#[cfg(feature = "postgres")]
const PUMP_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Control block shared by a [`Watcher`] and its LISTEN pump thread.
#[cfg(feature = "postgres")]
#[derive(Default)]
struct PumpCtl {
    state: Mutex<PumpState>,
    wake: Condvar,
}

#[cfg(feature = "postgres")]
#[derive(Default)]
struct PumpState {
    stopped: bool,
    /// Interrupts the live session's blocked `recv`.
    session: Option<sutegi_pg::ListenerShutdown>,
}

#[cfg(feature = "postgres")]
impl PumpCtl {
    fn stop(&self) {
        let mut st = lock(&self.state);
        st.stopped = true;
        if let Some(session) = st.session.take() {
            session.shutdown();
        }
        self.wake.notify_all();
    }

    /// Publish the live session's interrupt handle; `false` if already
    /// stopped (the caller must not start receiving).
    fn attach(&self, session: sutegi_pg::ListenerShutdown) -> bool {
        let mut st = lock(&self.state);
        if st.stopped {
            return false;
        }
        st.session = Some(session);
        true
    }

    /// Forget the dead session and wait out `backoff`; `false` once stopped.
    fn detach_and_wait(&self, backoff: Duration) -> bool {
        let mut st = lock(&self.state);
        st.session = None;
        let deadline = Instant::now() + backoff;
        while !st.stopped {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            st = self
                .wake
                .wait_timeout(st, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        false
    }
}

#[cfg(feature = "postgres")]
impl Watcher<crate::pg::Pg> {
    /// The shared NOTIFY channel every watched table reports on.
    const CHANNEL: &'static str = "sutegi_changes";

    fn listen(cfg: &sutegi_pg::Config) -> Result<sutegi_pg::Listener, String> {
        let mut listener = sutegi_pg::Listener::connect(cfg)?;
        listener.listen(Self::CHANNEL)?;
        Ok(listener)
    }

    /// Watch through the Postgres backend: a dedicated LISTEN session on a
    /// pump thread feeds the worker, so any pod's committed write wakes this
    /// process's watchers. Cluster scope. A dropped session is re-established
    /// with backoff, then every watch is requeried (notifications sent while
    /// it was down are gone).
    ///
    /// # Errors
    ///
    /// When the first LISTEN session can't be opened, or a thread can't be
    /// spawned.
    pub fn postgres(pg: &crate::pg::Pg) -> Result<Watcher<crate::pg::Pg>, String> {
        let cfg = pg.pool().config().clone();
        let first = Self::listen(&cfg)?;
        let feed = Arc::new(Feed::default());
        let ctl = Arc::new(PumpCtl::default());
        let (pump_feed, pump_ctl) = (feed.clone(), ctl.clone());
        std::thread::Builder::new()
            .name("sutegi-watch-listen".into())
            .spawn(move || pump(&cfg, first, &pump_feed, &pump_ctl))
            .map_err(|e| format!("watch: spawn listener: {e}"))?;
        let stop = ctl.clone();
        Watcher::assemble(
            pg.clone(),
            feed,
            Box::new(ensure_pg_trigger),
            Some(Box::new(move || stop.stop())),
        )
        .inspect_err(|_| ctl.stop())
    }
}

/// Drive LISTEN sessions until stopped: forward each notification to the
/// feed; when a session dies, back off, reconnect, and request a resync so
/// writes missed while disconnected still reach the watchers.
#[cfg(feature = "postgres")]
fn pump(cfg: &sutegi_pg::Config, first: sutegi_pg::Listener, feed: &Feed, ctl: &PumpCtl) {
    let mut next = Some(first);
    let mut backoff = PUMP_BACKOFF_MIN;
    loop {
        let mut listener = match next.take() {
            Some(listener) => listener,
            None => match Watcher::<crate::pg::Pg>::listen(cfg) {
                Ok(listener) => {
                    // LISTEN is live before the resync reads, so nothing
                    // committed from here on can slip between the two.
                    feed.resync();
                    backoff = PUMP_BACKOFF_MIN;
                    listener
                }
                Err(_) => {
                    if !ctl.detach_and_wait(backoff) {
                        return;
                    }
                    backoff = (backoff * 2).min(PUMP_BACKOFF_MAX);
                    continue;
                }
            },
        };
        match listener.shutdown_handle() {
            Ok(session) => {
                if !ctl.attach(session) {
                    return;
                }
            }
            Err(_) => {
                if !ctl.detach_and_wait(backoff) {
                    return;
                }
                continue;
            }
        }
        // recv() errors when the session dies — including via `stop` on
        // Watcher drop, which the wait below then observes.
        while let Ok(n) = listener.recv() {
            feed.changed(&n.payload);
        }
        if !ctl.detach_and_wait(backoff) {
            return;
        }
    }
}

/// Idempotently install the shared notify function + a statement-level
/// trigger on `table`. `_sutegi_`-named; triggers/functions are invisible to
/// schema introspection, so `migrate:drift` stays clean.
#[cfg(feature = "postgres")]
fn ensure_pg_trigger(pg: &crate::pg::Pg, table: &str) -> Result<(), String> {
    if !crate::builder::valid_identifier(table) || table.contains('*') {
        return Err(format!("invalid identifier: {table:?}"));
    }
    let trigger = format!("_sutegi_watch_{}", watch_key(table));
    pg.pool().batch(
        "CREATE OR REPLACE FUNCTION _sutegi_notify_change() RETURNS trigger \
         LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_notify('sutegi_changes', TG_TABLE_NAME); RETURN NULL; END $$",
    )?;
    let installed = pg
        .query_one(
            "SELECT 1 AS one FROM pg_trigger WHERE tgname = ? AND tgrelid = to_regclass(?)",
            &[
                crate::value::Value::Text(trigger.clone()),
                crate::value::Value::Text(table.to_string()),
            ],
        )?
        .is_some();
    if !installed {
        // Two watchers racing the CREATE is fine: 42710 = already there.
        match pg.pool().batch(&format!(
            "CREATE TRIGGER {trigger} \
             AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON {table} \
             FOR EACH STATEMENT EXECUTE FUNCTION _sutegi_notify_change()"
        )) {
            Ok(()) => {}
            Err(e) if e.contains("42710") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_classifies_added_updated_removed() {
        let row = |id: i64, v: &str| Json::obj(vec![("id", Json::int(id)), ("v", Json::str(v))]);
        let prev: HashMap<i64, Json> = [(1, row(1, "a")), (2, row(2, "b"))].into_iter().collect();
        let next: HashMap<i64, Json> = [(2, row(2, "B")), (3, row(3, "c"))].into_iter().collect();
        let change = diff("t", &prev, &next).unwrap();
        assert_eq!(change.added, vec![row(3, "c")]);
        assert_eq!(change.updated, vec![row(2, "B")]);
        assert_eq!(change.removed, vec![row(1, "a")]);
        // Identical snapshots → no change at all.
        assert!(diff("t", &next, &next).is_none());
    }

    #[cfg(feature = "sqlite")]
    fn watched_db() -> (crate::db::Db, Watcher<crate::db::Db>) {
        use crate::value::{ColType, Column, TableSchema};
        let db = crate::db::Db::memory().unwrap();
        for table in ["todos", "other"] {
            db.migrate(
                &TableSchema::new(table)
                    .column(Column::new("id", ColType::Integer).primary())
                    .column(Column::new("title", ColType::Text))
                    .column(Column::new("done", ColType::Boolean)),
            )
            .unwrap();
        }
        let watcher = Watcher::sqlite(&db);
        (db, watcher)
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_pushes_added_updated_removed() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        assert!(sub.rows().is_empty());

        let id = db
            .insert(
                "todos",
                &[
                    ("title", Value::Text("a".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )
            .unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("added");
        assert_eq!(change.added.len(), 1);
        assert!(change.updated.is_empty() && change.removed.is_empty());

        db.execute(
            "UPDATE todos SET done = ? WHERE id = ?",
            &[Value::Bool(true), Value::Int(id)],
        )
        .unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("updated");
        assert_eq!(change.updated.len(), 1);

        db.execute("DELETE FROM todos WHERE id = ?", &[Value::Int(id)])
            .unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("removed");
        assert_eq!(change.removed.len(), 1);
        assert_eq!(
            change.to_json().get("table").and_then(Json::as_str),
            Some("todos")
        );
    }

    /// A backend whose first read commits a write right after it, then
    /// stalls past the worker's debounce, as a preempted `watch()` would.
    #[cfg(feature = "sqlite")]
    #[derive(Clone)]
    struct WriteAfterFirstRead {
        db: crate::db::Db,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[cfg(feature = "sqlite")]
    impl Backend for WriteAfterFirstRead {
        fn query(&self, sql: &str, params: &[crate::value::Value]) -> Result<Vec<Json>, String> {
            let rows = self.db.query(sql, params)?;
            if self.armed.swap(false, Ordering::SeqCst) {
                self.db.execute(
                    "INSERT INTO todos (title, done) VALUES (?, ?)",
                    &[
                        crate::value::Value::Text("raced".into()),
                        crate::value::Value::Bool(false),
                    ],
                )?;
                std::thread::sleep(DEBOUNCE * 8);
            }
            Ok(rows)
        }
        fn execute(&self, sql: &str, params: &[crate::value::Value]) -> Result<usize, String> {
            self.db.execute(sql, params)
        }
        fn insert(
            &self,
            table: &str,
            cols: &[(&str, crate::value::Value)],
            pk: &str,
        ) -> Result<i64, String> {
            self.db.insert(table, cols, pk)
        }
        fn upsert(
            &self,
            table: &str,
            cols: &[(&str, crate::value::Value)],
            conflict: &str,
            pk: &str,
        ) -> Result<i64, String> {
            self.db.upsert(table, cols, conflict, pk)
        }
        fn migrate(&self, schema: &crate::value::TableSchema) -> Result<(), String> {
            self.db.migrate(schema)
        }
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn a_write_between_the_initial_query_and_registration_is_delivered() {
        let (db, _unused) = watched_db();
        let feed = Arc::new(Feed::default());
        let hook_feed = feed.clone();
        db.set_change_hook(Arc::new(move |table: &str| hook_feed.changed(table)));
        let backend = WriteAfterFirstRead {
            db,
            armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        };
        let watcher = Watcher::assemble(backend, feed, Box::new(|_, _| Ok(())), None).unwrap();

        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        assert!(sub.rows().is_empty());
        let change = sub
            .recv_timeout(Duration::from_secs(2))
            .expect("the raced insert must reach the subscription");
        assert_eq!(change.added.len(), 1);
        assert_eq!(
            change.added[0].get("title").and_then(Json::as_str),
            Some("raced")
        );
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_filters_noise() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        // Watch only undone todos.
        let sub = watcher
            .watch(
                QueryBuilder::table("todos").filter("done", "=", Value::Bool(false)),
                "id",
            )
            .unwrap();

        // A write to another table emits nothing.
        db.insert(
            "other",
            &[
                ("title", Value::Text("x".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
        assert!(sub.recv_timeout(Duration::from_millis(300)).is_none());

        // A row outside the watched predicate emits nothing either — the
        // requery runs, the diff is empty, the diff is swallowed.
        db.insert(
            "todos",
            &[
                ("title", Value::Text("done already".into())),
                ("done", Value::Bool(true)),
            ],
            "id",
        )
        .unwrap();
        assert!(sub.recv_timeout(Duration::from_millis(300)).is_none());

        // A matching row lands as one change.
        db.insert(
            "todos",
            &[
                ("title", Value::Text("live".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("added");
        assert_eq!(change.added.len(), 1);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_debounces_bursts_and_unregisters_on_drop() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();

        // A burst of writes coalesces into far fewer Change events than
        // writes (25ms debounce): typically 1, allow up to 3 on a slow box.
        for i in 0..20 {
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
        std::thread::sleep(Duration::from_millis(200));
        let mut events = 0;
        let mut seen = 0;
        while let Some(c) = sub.try_recv() {
            events += 1;
            seen += c.added.len();
        }
        assert_eq!(seen, 20, "no change may be lost");
        assert!(events <= 3, "expected coalescing, got {events} events");

        // Dropping the subscription unregisters it.
        drop(sub);
        assert!(watcher.registry.subs.lock().unwrap().is_empty());
    }

    #[cfg(feature = "sqlite")]
    fn watched_file_db(name: &str) -> (crate::db::Db, Watcher<crate::db::Db>, std::path::PathBuf) {
        use crate::backend::Backend;
        use crate::value::{ColType, Column, TableSchema};
        let dir = std::env::temp_dir().join(format!("sutegi-watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("watch.db");
        let db = crate::db::Db::open_pool(path.to_str().unwrap(), 4).unwrap();
        db.migrate(
            &TableSchema::new("todos")
                .column(Column::new("id", ColType::Integer).primary())
                .column(Column::new("title", ColType::Text))
                .column(Column::new("done", ColType::Boolean)),
        )
        .unwrap();
        let watcher = Watcher::sqlite(&db);
        (db, watcher, dir)
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_sees_a_transaction_longer_than_the_debounce() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher, dir) = watched_file_db("longtx");
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        db.transaction(|tx| {
            tx.insert(
                "todos",
                &[
                    ("title", Value::Text("slow".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )?;
            // Far past the debounce: a per-row signal would requery before
            // the commit and see nothing.
            std::thread::sleep(DEBOUNCE * 8);
            Ok(())
        })
        .unwrap();
        let change = sub
            .recv_timeout(Duration::from_secs(2))
            .expect("committed insert");
        assert_eq!(change.added.len(), 1);
        drop(sub);
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_ignores_rolled_back_writes() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher, dir) = watched_file_db("rollback");
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        let _ = db.transaction(|tx| {
            tx.insert(
                "todos",
                &[
                    ("title", Value::Text("never".into())),
                    ("done", Value::Bool(false)),
                ],
                "id",
            )?;
            Err::<(), String>("abort".into())
        });
        assert!(sub.recv_timeout(Duration::from_millis(300)).is_none());
        drop(sub);
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_sees_an_unfiltered_delete() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        for i in 0..3 {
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
        // Let the inserts' own signals drain first.
        std::thread::sleep(DEBOUNCE * 6);
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        assert_eq!(sub.rows().len(), 3);
        // No WHERE: SQLite's truncate optimisation skips per-row hooks.
        db.execute("DELETE FROM todos", &[]).unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("removed");
        assert_eq!(change.removed.len(), 3);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_watch_matches_table_names_case_insensitively() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        let sub = watcher.watch(QueryBuilder::table("Todos"), "id").unwrap();
        db.insert(
            "todos",
            &[
                ("title", Value::Text("x".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
        let change = sub.recv_timeout(Duration::from_secs(2)).expect("added");
        assert_eq!(change.added.len(), 1);
        assert_eq!(change.table, "Todos");
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn slow_subscriber_gets_one_coalesced_latest_change() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        let sub = watcher.watch(QueryBuilder::table("todos"), "id").unwrap();
        let mut ids = Vec::new();
        for i in 0..3 {
            ids.push(
                db.insert(
                    "todos",
                    &[
                        ("title", Value::Text(format!("t{i}"))),
                        ("done", Value::Bool(false)),
                    ],
                    "id",
                )
                .unwrap(),
            );
            // Each write lands in its own worker round.
            std::thread::sleep(DEBOUNCE * 6);
        }
        db.execute("DELETE FROM todos WHERE id = ?", &[Value::Int(ids[0])])
            .unwrap();
        std::thread::sleep(DEBOUNCE * 6);
        // The subscriber never read: it holds one pending change, the net
        // diff from what it last saw to now.
        let change = sub.try_recv().expect("one pending change");
        assert_eq!(change.added.len(), 2);
        assert!(change.removed.is_empty() && change.updated.is_empty());
        assert!(sub.try_recv().is_none());
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn watch_requires_the_pk_in_the_selection() {
        use crate::backend::Backend;
        use crate::value::Value;
        let (db, watcher) = watched_db();
        db.insert(
            "todos",
            &[
                ("title", Value::Text("x".into())),
                ("done", Value::Bool(false)),
            ],
            "id",
        )
        .unwrap();
        // The diff keys on the pk, so a selection without it is an error.
        let err = watcher
            .watch(QueryBuilder::table("todos").select(&["title"]), "id")
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains("missing pk"), "{err}");
    }
}
