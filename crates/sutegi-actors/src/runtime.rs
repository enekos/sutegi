//! The M:N scheduler: a few worker threads run many actors, one turn at a
//! time.
//!
//! Each worker owns a local run queue plus a one-task "next" slot. A message
//! sent from inside a handler schedules its receiver into the sender's next
//! slot, so a request/response pair runs back to back on one warm core with
//! no wake-up (the Go/Tokio LIFO trick). Everything else goes to the back of
//! the local queue, or to the shared injector when the sender is not a worker.
//! Idle workers steal half of a busy worker's queue before parking.
//!
//! Fairness comes from the turn budget, the BEAM's reductions in message
//! form: an actor handles at most `budget` messages per turn, then goes to
//! the back of the queue. The next slot is capped at [`MAX_NEXT_STREAK`]
//! consecutive uses so a ping-pong pair cannot starve its worker's queue, and
//! the injector is polled every [`INJECTOR_EVERY`] ticks so outside senders
//! are never starved by local work.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use sutegi_json::Json;

use crate::mailbox::Signal;
use crate::process::{self, ActorRef, ExitHook};
use crate::timers::Timers;
use crate::{Actor, ActorState, ActorStatus, Opts, Pid};

/// Consecutive next-slot runs before a worker must take from its queue.
const MAX_NEXT_STREAK: u32 = 16;
/// Every this many ticks a worker polls the injector before its own queue.
const INJECTOR_EVERY: u32 = 61;
/// Upper bound on a park; a safety net, not the wake-up mechanism.
const PARK_TIMEOUT: Duration = Duration::from_millis(50);
/// Most tasks a worker moves from the injector to its own queue at once.
const INJECTOR_BATCH: usize = 32;
const TABLE_SHARDS: usize = 16;

const PHASE_RUNNING: u8 = 0;
const PHASE_STOPPING: u8 = 1;
const PHASE_STOPPED: u8 = 2;

/// Worker index of a thread that is not a worker of the runtime in `CURRENT`.
const NOT_A_WORKER: usize = usize::MAX;
/// Marks the thread driving a deterministic runtime.
const DRIVER: usize = usize::MAX - 1;

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// (runtime id, worker index) of the runtime this thread is running.
    static CURRENT: Cell<(u64, usize)> = const { Cell::new((0, NOT_A_WORKER)) };
}

/// True on a thread that is running actors (of any runtime) right now:
/// blocking there would hold a scheduler thread.
pub(crate) fn in_actor() -> bool {
    CURRENT.get().1 != NOT_A_WORKER
}

/// One schedulable actor, type-erased.
pub(crate) trait Runnable: Send + Sync {
    /// Run one turn. The caller has removed the task from every queue.
    fn run(self: Arc<Self>, rt: &Arc<Inner>);
    fn pid(&self) -> Pid;
    fn status(&self) -> ActorStatus;
    /// Ask the actor to stop with [`crate::ExitReason::Shutdown`].
    fn shutdown(&self);
    fn signal(&self, signal: Signal);
    /// Run `hook` once on exit (at once if already exited).
    fn on_exit(&self, hook: ExitHook);
}

pub(crate) type Task = Arc<dyn Runnable>;

/// Where a newly runnable task goes on the current worker.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The next slot: run right after the current task (message hand-off).
    Next,
    /// The back of the queue (spawns, budget exhaustion).
    Back,
}

/// Runtime settings. `Config::default()` sizes the pool to the machine.
#[derive(Clone, Debug)]
pub struct Config {
    workers: usize,
    budget: usize,
    spin: Duration,
    name: String,
    shutdown_timeout: Duration,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            workers: std::thread::available_parallelism().map_or(4, |n| n.get()),
            budget: 64,
            spin: Duration::from_micros(50),
            name: "actors".to_string(),
            shutdown_timeout: Duration::from_secs(5),
        }
    }
}

impl Config {
    pub fn new() -> Config {
        Config::default()
    }

    /// Scheduler threads (default: available parallelism, minimum 1).
    pub fn workers(mut self, n: usize) -> Config {
        self.workers = n.max(1);
        self
    }

    /// Messages an actor may handle per turn before yielding its worker
    /// (default 64, minimum 1). Lower is fairer, higher batches better.
    pub fn budget(mut self, n: usize) -> Config {
        self.budget = n.max(1);
        self
    }

    /// How long an idle worker keeps looking for work before it parks
    /// (default 50 µs; the BEAM's scheduler busy-wait). Waking a parked
    /// thread costs microseconds, so a short spin keeps bursty senders off
    /// that path; at most half the workers spin at once. Zero parks at once.
    pub fn spin(mut self, spin: Duration) -> Config {
        self.spin = spin;
        self
    }

    /// Prefix for worker thread names (`<name>-<i>`).
    pub fn name(mut self, name: &str) -> Config {
        self.name = name.to_string();
        self
    }

    /// How long [`Runtime::shutdown`] waits for actors to finish stopping.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Config {
        self.shutdown_timeout = timeout;
        self
    }
}

/// Scheduler counters from [`Runtime::stats`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeStats {
    pub workers: usize,
    /// Live actors.
    pub actors: usize,
    /// Runnable actors waiting in queues (next slots excluded).
    pub queued: usize,
    /// Pending timers (a cancelled one counts until its deadline).
    pub timers: usize,
    /// Workers parked for lack of work.
    pub idle_workers: usize,
}

/// An actor runtime: a pool of scheduler threads and the table of every
/// live actor. Clone it freely; the pool shuts down when the last clone drops
/// (or on [`Runtime::shutdown`]), stopping every actor with
/// [`crate::ExitReason::Shutdown`].
#[derive(Clone)]
pub struct Runtime {
    owner: Arc<Owner>,
}

struct Owner {
    inner: Arc<Inner>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stats = self.stats();
        f.debug_struct("Runtime")
            .field("workers", &stats.workers)
            .field("actors", &stats.actors)
            .field("deterministic", &self.owner.inner.rng.is_some())
            .finish()
    }
}

impl Default for Runtime {
    fn default() -> Runtime {
        Runtime::new()
    }
}

impl Runtime {
    /// A runtime with the default [`Config`].
    pub fn new() -> Runtime {
        Runtime::with_config(Config::default())
    }

    pub fn with_config(config: Config) -> Runtime {
        let inner = Arc::new(Inner::new(&config, None));
        let mut joins = Vec::with_capacity(config.workers);
        for w in 0..config.workers {
            let worker_inner = Arc::clone(&inner);
            let join = std::thread::Builder::new()
                .name(format!("{}-{w}", config.name))
                .spawn(move || worker_loop(&worker_inner, w))
                .expect("spawn actor scheduler thread");
            joins.push(join);
        }
        *inner.joins.lock().unwrap_or_else(PoisonError::into_inner) = joins;
        Runtime {
            owner: Arc::new(Owner { inner }),
        }
    }

    /// A single-threaded runtime for tests: nothing runs until the caller
    /// drives it with [`Runtime::run_until_idle`] (an `ask` drives it too),
    /// and runnable actors are picked in an order fixed by `seed`. The same
    /// seed replays the same interleaving.
    pub fn deterministic(seed: u64) -> Runtime {
        let config = Config::default().workers(1);
        let inner = Arc::new(Inner::new(&config, Some(seed)));
        Runtime {
            owner: Arc::new(Owner { inner }),
        }
    }

    pub(crate) fn inner(&self) -> &Arc<Inner> {
        &self.owner.inner
    }

    /// Spawn an actor with default [`Opts`].
    pub fn spawn<A: Actor>(&self, actor: A) -> ActorRef<A::Msg> {
        process::spawn(self.inner(), actor, Opts::default())
    }

    pub fn spawn_opts<A: Actor>(&self, actor: A, opts: Opts) -> ActorRef<A::Msg> {
        process::spawn(self.inner(), actor, opts)
    }

    /// Deterministic runtimes only: run turns until no actor is runnable.
    /// Returns how many turns ran; always 0 on a threaded runtime.
    pub fn run_until_idle(&self) -> usize {
        let mut turns = 0;
        while self.inner().step() {
            turns += 1;
        }
        turns
    }

    /// Deterministic runtimes only: move the virtual clock forward by `by`,
    /// fire the timers that came due, and run until idle. Returns how many
    /// turns ran. Time never moves on its own on such a runtime.
    pub fn advance(&self, by: std::time::Duration) -> usize {
        if !self.inner().is_deterministic() {
            return 0;
        }
        self.inner().timers.advance(by);
        self.run_until_idle()
    }

    /// Status of every live actor, ordered by pid.
    pub fn snapshot(&self) -> Vec<ActorStatus> {
        let mut all: Vec<ActorStatus> = self
            .inner()
            .table
            .all()
            .iter()
            .map(|t| t.status())
            .collect();
        all.sort_by_key(|s| s.pid);
        all
    }

    /// The snapshot plus scheduler counters as JSON — the `/__actors` body.
    pub fn snapshot_json(&self) -> Json {
        let stats = self.stats();
        Json::obj(vec![
            (
                "runtime",
                Json::obj(vec![
                    ("workers", Json::int(stats.workers as i64)),
                    ("actors", Json::int(stats.actors as i64)),
                    ("queued", Json::int(stats.queued as i64)),
                    ("timers", Json::int(stats.timers as i64)),
                    ("idle_workers", Json::int(stats.idle_workers as i64)),
                ]),
            ),
            (
                "actors",
                Json::arr(self.snapshot().iter().map(status_json).collect()),
            ),
        ])
    }

    pub fn stats(&self) -> RuntimeStats {
        let inner = self.inner();
        RuntimeStats {
            workers: inner.locals.len(),
            actors: inner.table.len(),
            queued: inner.queued.load(Ordering::Relaxed),
            timers: inner.timers.len(),
            idle_workers: inner.idle.load(Ordering::Relaxed),
        }
    }

    /// Stop every actor ([`crate::ExitReason::Shutdown`]), wait up to the
    /// configured timeout for them to finish, then stop the workers.
    /// Idempotent. Called from inside an actor it cannot join the worker it
    /// runs on; the workers then exit on their own after the current turn.
    pub fn shutdown(&self) {
        self.inner().shutdown();
    }
}

fn status_json(a: &ActorStatus) -> Json {
    Json::obj(vec![
        ("pid", Json::int(a.pid.as_u64() as i64)),
        (
            "name",
            a.name.as_deref().map(Json::str).unwrap_or(Json::Null),
        ),
        (
            "state",
            Json::str(match a.state {
                ActorState::Idle => "idle",
                ActorState::Scheduled => "scheduled",
                ActorState::Running => "running",
            }),
        ),
        ("mailbox_len", Json::int(a.mailbox_len as i64)),
        ("mailbox_cap", Json::int(a.mailbox_cap as i64)),
        ("messages", Json::int(a.messages as i64)),
    ])
}

struct LocalQueue {
    next: Option<Task>,
    queue: VecDeque<Task>,
}

/// The live-actor table, sharded by pid so spawns and exits on different
/// workers rarely meet on one lock.
struct Table {
    shards: Box<[Mutex<HashMap<u64, Task>>]>,
    len: AtomicUsize,
    empty_lock: Mutex<()>,
    empty: Condvar,
}

impl Table {
    fn new() -> Table {
        Table {
            shards: (0..TABLE_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
            len: AtomicUsize::new(0),
            empty_lock: Mutex::new(()),
            empty: Condvar::new(),
        }
    }

    /// Poison policy: recover; inserts and removes are single map operations.
    fn shard(&self, pid: Pid) -> MutexGuard<'_, HashMap<u64, Task>> {
        self.shards[(pid.as_u64() as usize) % TABLE_SHARDS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, task: Task) {
        let pid = task.pid();
        self.shard(pid).insert(pid.as_u64(), task);
        self.len.fetch_add(1, Ordering::AcqRel);
    }

    fn remove(&self, pid: Pid) {
        if self.shard(pid).remove(&pid.as_u64()).is_some()
            && self.len.fetch_sub(1, Ordering::AcqRel) == 1
        {
            let _guard = self
                .empty_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.empty.notify_all();
        }
    }

    fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    fn get(&self, pid: Pid) -> Option<Task> {
        self.shard(pid).get(&pid.as_u64()).cloned()
    }

    fn all(&self) -> Vec<Task> {
        let mut out = Vec::with_capacity(self.len());
        for shard in &self.shards {
            let shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
            out.extend(shard.values().cloned());
        }
        out
    }

    fn wait_empty(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .empty_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while self.len() > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            guard = self
                .empty
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

pub(crate) struct Inner {
    id: u64,
    budget: usize,
    spin: Duration,
    locals: Box<[Mutex<LocalQueue>]>,
    injector: Mutex<VecDeque<Task>>,
    /// Tasks in the injector and local queues — work another worker could
    /// take. Next slots are excluded: only their owner runs them.
    queued: AtomicUsize,
    /// Workers spinning in `search`.
    searching: AtomicUsize,
    /// Mirrors `sleepers.len()` for the lock-free check in `notify_one`.
    idle: AtomicUsize,
    /// Parked workers. A notifier pops one and unparks it directly: one
    /// futex/ulock wake, no shared condvar to thunder on.
    sleepers: Mutex<Vec<Thread>>,
    table: Table,
    phase: AtomicU8,
    joins: Mutex<Vec<JoinHandle<()>>>,
    shutdown_lock: Mutex<()>,
    shutdown_timeout: Duration,
    next_pid: AtomicU64,
    /// Present on a deterministic runtime: the xorshift state that picks the
    /// next task.
    rng: Option<Mutex<u64>>,
    timers: Arc<Timers>,
    names: crate::names::Names,
}

impl Inner {
    fn new(config: &Config, seed: Option<u64>) -> Inner {
        Inner {
            id: NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed),
            budget: config.budget,
            spin: config.spin,
            locals: (0..config.workers)
                .map(|_| {
                    Mutex::new(LocalQueue {
                        next: None,
                        queue: VecDeque::new(),
                    })
                })
                .collect(),
            injector: Mutex::new(VecDeque::new()),
            queued: AtomicUsize::new(0),
            searching: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            sleepers: Mutex::new(Vec::new()),
            table: Table::new(),
            phase: AtomicU8::new(PHASE_RUNNING),
            joins: Mutex::new(Vec::new()),
            shutdown_lock: Mutex::new(()),
            shutdown_timeout: config.shutdown_timeout,
            next_pid: AtomicU64::new(1),
            rng: seed.map(|s| Mutex::new(s | 1)),
            timers: Timers::new(seed.is_some()),
            names: crate::names::Names::default(),
        }
    }

    pub(crate) fn timers(&self) -> &Arc<Timers> {
        &self.timers
    }

    pub(crate) fn budget(&self) -> usize {
        self.budget
    }

    pub(crate) fn next_pid(&self) -> Pid {
        Pid::new(self.next_pid.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn accepting(&self) -> bool {
        self.phase.load(Ordering::Acquire) == PHASE_RUNNING
    }

    pub(crate) fn is_deterministic(&self) -> bool {
        self.rng.is_some()
    }

    pub(crate) fn register(&self, task: Task) {
        self.table.insert(task);
    }

    /// The live process with this pid, if any.
    pub(crate) fn lookup(&self, pid: Pid) -> Option<Task> {
        self.table.get(pid)
    }

    pub(crate) fn names(&self) -> &crate::names::Names {
        &self.names
    }

    pub(crate) fn next_ref(&self) -> u64 {
        self.next_pid.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn unregister(&self, pid: Pid) {
        self.table.remove(pid);
    }

    /// The worker index when the calling thread is one of this runtime's
    /// workers.
    fn current_worker(&self) -> Option<usize> {
        let (rt, w) = CURRENT.get();
        (rt == self.id && w < self.locals.len() && self.rng.is_none()).then_some(w)
    }

    /// True when the calling thread is running this runtime's actors (a
    /// worker, or the driver of a deterministic runtime).
    fn on_scheduler(&self) -> bool {
        let (rt, w) = CURRENT.get();
        rt == self.id && w != NOT_A_WORKER
    }

    pub(crate) fn schedule(&self, task: Task, place: Place) {
        let Some(w) = self.current_worker() else {
            self.injector
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(task);
            self.queued.fetch_add(1, Ordering::SeqCst);
            self.notify_one();
            return;
        };
        let mut local = self.locals[w]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let spilled = match place {
            Place::Next => match local.next.replace(task) {
                Some(prev) => {
                    local.queue.push_back(prev);
                    true
                }
                None => false,
            },
            Place::Back => {
                local.queue.push_back(task);
                true
            }
        };
        drop(local);
        if spilled {
            self.queued.fetch_add(1, Ordering::SeqCst);
            self.notify_one();
        }
    }

    fn sleepers(&self) -> MutexGuard<'_, Vec<Thread>> {
        self.sleepers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Spin briefly looking for work before parking — but only while fewer
    /// than half the workers are already searching, so idle workers don't
    /// all hammer each other's queues (Go's spinning-M cap).
    fn search(&self, w: usize, tick: u32, streak: &mut u32) -> Option<Task> {
        let cap = (self.locals.len() / 2).max(1);
        if self.searching.fetch_add(1, Ordering::SeqCst) >= cap {
            self.searching.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let deadline = Instant::now() + self.spin;
        let found = loop {
            std::thread::yield_now();
            let found = self.find(w, tick, streak);
            if found.is_some() || Instant::now() >= deadline {
                break found;
            }
        };
        // The last searcher to find work hands the search on: there may be
        // more where that came from, and notifiers skipped waking anyone
        // while it was searching.
        if self.searching.fetch_sub(1, Ordering::SeqCst) == 1
            && found.is_some()
            && self.queued.load(Ordering::SeqCst) > 0
        {
            self.notify_one();
        }
        found
    }

    fn notify_one(&self) {
        // SeqCst orders this against `search` and `park`: the notifier
        // publishes work and then reads `searching`/`idle`; a searcher
        // decrements `searching` and a parker lists itself before reading
        // `queued`. So either a worker sees the work, or this sees a worker
        // to leave it to (a searcher) or to wake (a sleeper).
        if self.searching.load(Ordering::SeqCst) > 0 {
            return;
        }
        if self.idle.load(Ordering::SeqCst) > 0 {
            let woken = {
                let mut sleepers = self.sleepers();
                let woken = sleepers.pop();
                self.idle.store(sleepers.len(), Ordering::SeqCst);
                woken
            };
            if let Some(thread) = woken {
                thread.unpark();
            }
        }
    }

    fn notify_all(&self) {
        let woken = {
            let mut sleepers = self.sleepers();
            self.idle.store(0, Ordering::SeqCst);
            std::mem::take(&mut *sleepers)
        };
        for thread in woken {
            thread.unpark();
        }
    }

    fn park(&self) {
        let me = std::thread::current();
        let id = me.id();
        {
            let mut sleepers = self.sleepers();
            sleepers.push(me);
            self.idle.store(sleepers.len(), Ordering::SeqCst);
        }
        if self.queued.load(Ordering::SeqCst) == 0
            && self.phase.load(Ordering::Acquire) != PHASE_STOPPED
        {
            std::thread::park_timeout(PARK_TIMEOUT);
        }
        // Still listed if nobody popped us (timeout, or work seen above).
        let mut sleepers = self.sleepers();
        if let Some(i) = sleepers.iter().position(|t| t.id() == id) {
            sleepers.swap_remove(i);
            self.idle.store(sleepers.len(), Ordering::SeqCst);
        }
    }

    fn find(&self, w: usize, tick: u32, streak: &mut u32) -> Option<Task> {
        if tick.is_multiple_of(INJECTOR_EVERY)
            && let Some(task) = self.pop_injector(w)
        {
            return Some(task);
        }
        {
            let mut local = self.locals[w]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if *streak < MAX_NEXT_STREAK
                && let Some(task) = local.next.take()
            {
                *streak += 1;
                return Some(task);
            }
            *streak = 0;
            if let Some(task) = local.queue.pop_front() {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                return Some(task);
            }
            if let Some(task) = local.next.take() {
                return Some(task);
            }
        }
        self.pop_injector(w).or_else(|| self.steal(w))
    }

    fn pop_injector(&self, w: usize) -> Option<Task> {
        let mut injector = self.injector.lock().unwrap_or_else(PoisonError::into_inner);
        let task = injector.pop_front()?;
        self.queued.fetch_sub(1, Ordering::SeqCst);
        let share = (injector.len() / self.locals.len()).min(INJECTOR_BATCH);
        if share > 0 {
            let moved: Vec<Task> = injector.drain(..share).collect();
            drop(injector);
            self.locals[w]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queue
                .extend(moved);
        }
        Some(task)
    }

    fn steal(&self, w: usize) -> Option<Task> {
        let n = self.locals.len();
        for i in 1..n {
            let victim = (w + i) % n;
            let mut taken: VecDeque<Task> = {
                let mut v = self.locals[victim]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let half = v.queue.len().div_ceil(2);
                if half == 0 {
                    continue;
                }
                v.queue.drain(..half).collect()
            };
            let first = taken.pop_front();
            self.queued.fetch_sub(1, Ordering::SeqCst);
            if !taken.is_empty() {
                self.locals[w]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .queue
                    .extend(taken);
            }
            return first;
        }
        None
    }

    /// Deterministic runtimes: run one seeded-random runnable task.
    pub(crate) fn step(self: &Arc<Self>) -> bool {
        let Some(rng) = &self.rng else {
            return false;
        };
        let task = {
            let mut injector = self.injector.lock().unwrap_or_else(PoisonError::into_inner);
            if injector.is_empty() {
                return false;
            }
            let pick = {
                let mut state = rng.lock().unwrap_or_else(PoisonError::into_inner);
                *state ^= *state << 13;
                *state ^= *state >> 7;
                *state ^= *state << 17;
                (*state % injector.len() as u64) as usize
            };
            injector.remove(pick)
        };
        let Some(task) = task else {
            return false;
        };
        self.queued.fetch_sub(1, Ordering::SeqCst);
        let saved = CURRENT.replace((self.id, DRIVER));
        task.run(self);
        CURRENT.set(saved);
        true
    }

    fn shutdown(self: &Arc<Self>) {
        let _serial = self
            .shutdown_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.phase.load(Ordering::Acquire) == PHASE_STOPPED {
            return;
        }
        self.phase.store(PHASE_STOPPING, Ordering::Release);
        self.timers.shutdown();
        for task in self.table.all() {
            task.shutdown();
        }
        if self.rng.is_some() {
            while self.step() {}
        } else if !self.on_scheduler() {
            self.table.wait_empty(self.shutdown_timeout);
        }
        self.phase.store(PHASE_STOPPED, Ordering::Release);
        self.notify_all();
        let joins = std::mem::take(&mut *self.joins.lock().unwrap_or_else(PoisonError::into_inner));
        if !self.on_scheduler() {
            for join in joins {
                // A worker only exits by returning; a panic here is a
                // scheduler bug and is already reported by the panic hook.
                let _unused = join.join();
            }
        }
        // Break the runtime <-> task cycle for whatever never got to run.
        self.injector
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        for local in &self.locals {
            let mut local = local.lock().unwrap_or_else(PoisonError::into_inner);
            local.next = None;
            local.queue.clear();
        }
    }
}

fn worker_loop(inner: &Arc<Inner>, w: usize) {
    CURRENT.set((inner.id, w));
    let mut tick: u32 = 0;
    let mut streak: u32 = 0;
    while inner.phase.load(Ordering::Acquire) != PHASE_STOPPED {
        tick = tick.wrapping_add(1);
        if let Some(task) = inner.find(w, tick, &mut streak) {
            task.run(inner);
            continue;
        }
        match inner.search(w, tick, &mut streak) {
            Some(task) => task.run(inner),
            None => inner.park(),
        }
    }
    CURRENT.set((0, NOT_A_WORKER));
}
