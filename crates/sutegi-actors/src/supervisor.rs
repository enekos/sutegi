//! OTP-style supervision: restart policies, strategies, intensity caps —
//! and the supervisor is itself an actor on the runtime.
//!
//! A child's exit reaches the supervisor as a message. Restarting dependents
//! (`RestForOne`, `OneForAll`) or shutting down stops children one by one in
//! reverse start order and waits for each exit message before going on, so
//! ordering holds without ever blocking a scheduler thread. Backoff is a
//! timer. Supervisors nest ([`ChildSpec::supervisor`]), grow at runtime
//! ([`DynamicSupervisor`]), and shard by key ([`PartitionSupervisor`]).

use std::collections::VecDeque;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::RangeInclusive;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::process::await_slot;
use crate::reply::Slot;
use crate::{
    Actor, ActorRef, Addr, AskError, Ctx, ExitReason, Flow, Opts, Pid, ReplyTo, Runtime, TellError,
    panic_message,
};

/// When a child is (re)started after exiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    /// Always restart, on any exit. The default — for children that must run
    /// for the life of the app.
    Permanent,
    /// Restart only on an abnormal exit ([`ExitReason::is_abnormal`]).
    Transient,
    /// Never restart.
    Temporary,
}

/// How siblings are involved when one child needs a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    /// Restart only the child that exited. The default.
    OneForOne,
    /// Restart the exited child and every child started after it, in start
    /// order — for children that depend on earlier siblings.
    RestForOne,
    /// Restart every child, in start order.
    OneForAll,
}

/// A child template: how to build it, when to restart it, and the
/// [`Addr`] every generation answers at.
pub struct ChildSpec<A: Actor> {
    name: Arc<str>,
    restart: Restart,
    backoff: Duration,
    mailbox: usize,
    factory: Box<dyn FnMut() -> A + Send>,
    addr: Addr<A::Msg>,
}

impl<A: Actor> fmt::Debug for ChildSpec<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildSpec")
            .field("name", &self.name)
            .field("restart", &self.restart)
            .finish()
    }
}

impl<A: Actor> ChildSpec<A> {
    /// A child named `name`, built fresh by `factory` on every (re)start —
    /// so a restarted child never inherits state from the crashed one.
    pub fn new(name: &str, factory: impl FnMut() -> A + Send + 'static) -> ChildSpec<A> {
        ChildSpec {
            name: Arc::from(name),
            restart: Restart::Permanent,
            backoff: Duration::ZERO,
            mailbox: 1024,
            factory: Box::new(factory),
            addr: Addr::new(name),
        }
    }

    pub fn restart(mut self, restart: Restart) -> ChildSpec<A> {
        self.restart = restart;
        self
    }

    /// Wait this long before restarting the child.
    pub fn backoff(mut self, backoff: Duration) -> ChildSpec<A> {
        self.backoff = backoff;
        self
    }

    /// Mailbox capacity of every generation (default 1024).
    pub fn mailbox(mut self, cap: usize) -> ChildSpec<A> {
        self.mailbox = cap.max(1);
        self
    }

    /// The address of whichever generation is running. Stable across
    /// restarts: keep it, not an `ActorRef`.
    pub fn addr(&self) -> Addr<A::Msg> {
        self.addr.clone()
    }

    /// Answer at an address made elsewhere — for specs built inside a
    /// nested supervisor's factory, which runs again on every restart.
    pub fn bind(mut self, addr: &Addr<A::Msg>) -> ChildSpec<A> {
        self.addr = addr.clone();
        self
    }
}

impl ChildSpec<SupervisorActor> {
    /// A nested supervisor, rebuilt by `factory` on every restart. If it
    /// gives up (intensity exceeded) it exits abnormally, and this
    /// supervisor applies its own policy — the tree escalates.
    pub fn supervisor(
        name: &str,
        mut factory: impl FnMut() -> Supervisor + Send + 'static,
    ) -> ChildSpec<SupervisorActor> {
        ChildSpec::new(name, move || factory().into_actor(None))
    }
}

struct Started {
    pid: Pid,
    stop: Box<dyn Fn() + Send>,
}

/// A `ChildSpec<A>` with `A` erased.
trait Child: Send {
    fn name(&self) -> &Arc<str>;
    fn restart(&self) -> Restart;
    fn backoff(&self) -> Duration;
    fn start(&mut self, ctx: &Ctx<SupervisorActor>) -> Result<Started, String>;
}

impl<A: Actor> Child for ChildSpec<A> {
    fn name(&self) -> &Arc<str> {
        &self.name
    }

    fn restart(&self) -> Restart {
        self.restart
    }

    fn backoff(&self) -> Duration {
        self.backoff
    }

    fn start(&mut self, ctx: &Ctx<SupervisorActor>) -> Result<Started, String> {
        // A panicking factory is a crash like any other, not the
        // supervisor's death.
        let actor = catch_unwind(AssertUnwindSafe(&mut self.factory))
            .map_err(|panic| panic_message(&panic))?;
        let child = ctx.spawn_opts(actor, Opts::new().name(&self.name).mailbox(self.mailbox));
        self.addr.bind(&child);
        let sup = ctx.myself();
        child.on_exit(Box::new(move |pid, reason| {
            // A supervisor that is already gone has nothing to restart.
            let _gone = sup.force_tell(SupervisorMsg(Event::ChildExit {
                pid,
                reason: reason.clone(),
            }));
        }));
        let pid = child.pid();
        Ok(Started {
            pid,
            stop: Box::new(move || child.stop()),
        })
    }
}

/// Why [`Supervisor::start`] failed: a child's factory panicked on its first
/// start (the OTP `init` failure), or `start` was called from inside a
/// handler, where waiting for that answer would block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartError {
    pub child: String,
    pub reason: String,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "child {:?} failed to start: {}", self.child, self.reason)
    }
}

impl std::error::Error for StartError {}

/// Lifecycle state of a supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorState {
    Running,
    Stopped,
    /// Restart intensity exceeded (or a first start failed) — every child
    /// was shut down and the supervisor gave up.
    Failed,
}

/// One child in a [`SupervisorStatus`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildStatus {
    pub name: String,
    /// The current generation, if one is running.
    pub pid: Option<Pid>,
    pub restarts: u64,
    /// How the most recent generation ended.
    pub last_exit: Option<ExitReason>,
}

/// A point-in-time snapshot of a supervisor.
#[derive(Clone, Debug)]
pub struct SupervisorStatus {
    pub name: String,
    pub pid: Pid,
    pub state: SupervisorState,
    /// Restarts within the current intensity window.
    pub recent_restarts: usize,
    pub max_restarts: usize,
    pub children: Vec<ChildStatus>,
}

const SUP_RUNNING: u8 = 0;
const SUP_STOPPED: u8 = 1;
const SUP_FAILED: u8 = 2;

/// What the handle reads without asking the supervisor.
struct SupShared {
    name: String,
    state: AtomicU8,
    recent_restarts: AtomicU64,
    max_restarts: usize,
    dynamic: bool,
    children: Mutex<Vec<ChildStatus>>,
}

impl SupShared {
    fn children(&self) -> MutexGuard<'_, Vec<ChildStatus>> {
        self.children.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The supervisor's message type. Opaque: talk to a supervisor through its
/// [`SupervisorHandle`].
pub struct SupervisorMsg(Event);

impl fmt::Debug for SupervisorMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SupervisorMsg")
    }
}

enum Event {
    ChildExit { pid: Pid, reason: ExitReason },
    StartFailed { child: usize, reason: String },
    Restart { first: usize, last: usize },
    Add(Box<dyn Child>),
    Shutdown,
    Fail(String),
}

/// OTP-style supervisor: owns a set of children on a [`Runtime`], restarts
/// them per their [`Restart`] policy and the supervisor's [`Strategy`], and
/// gives up (stopping every child) when restarts exceed the intensity cap.
///
/// ```
/// use sutegi_actors::{Actor, ChildSpec, Ctx, Flow, Runtime, Supervisor, SupervisorState};
///
/// struct Worker;
/// impl Actor for Worker {
///     type Msg = ();
///     fn handle(&mut self, _msg: (), _ctx: &mut Ctx<Self>) -> Flow {
///         Flow::Continue
///     }
/// }
///
/// let rt = Runtime::new();
/// let worker = ChildSpec::new("worker-1", || Worker);
/// let addr = worker.addr();
/// let sup = Supervisor::new("pipeline")
///     .child(worker)
///     .start(&rt)
///     .expect("every child started");
/// addr.tell(()).unwrap();
/// assert_eq!(sup.status().state, SupervisorState::Running);
/// sup.stop();
/// ```
pub struct Supervisor {
    name: String,
    strategy: Strategy,
    max_restarts: usize,
    window: Duration,
    children: Vec<Box<dyn Child>>,
    dynamic: Option<usize>,
}

impl fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Supervisor")
            .field("name", &self.name)
            .field("strategy", &self.strategy)
            .field("children", &self.children.len())
            .finish()
    }
}

impl Supervisor {
    /// A supervisor named `name` with [`Strategy::OneForOne`] and an
    /// intensity of 3 restarts per 5 seconds (OTP's defaults).
    pub fn new(name: &str) -> Supervisor {
        Supervisor {
            name: name.to_string(),
            strategy: Strategy::OneForOne,
            max_restarts: 3,
            window: Duration::from_secs(5),
            children: Vec::new(),
            dynamic: None,
        }
    }

    pub fn strategy(mut self, strategy: Strategy) -> Supervisor {
        self.strategy = strategy;
        self
    }

    /// Give up after `max_restarts` within `window`: every child is stopped
    /// and the supervisor exits with [`SupervisorState::Failed`].
    pub fn intensity(mut self, max_restarts: usize, window: Duration) -> Supervisor {
        self.max_restarts = max_restarts;
        self.window = window;
        self
    }

    pub fn child<A: Actor>(mut self, spec: ChildSpec<A>) -> Supervisor {
        self.children.push(Box::new(spec));
        self
    }

    fn into_actor(self, ready: Option<Arc<Slot<Result<(), StartError>>>>) -> SupervisorActor {
        SupervisorActor {
            shared: Arc::new(SupShared {
                name: self.name,
                state: AtomicU8::new(SUP_RUNNING),
                recent_restarts: AtomicU64::new(0),
                max_restarts: self.max_restarts,
                dynamic: self.dynamic.is_some(),
                children: Mutex::new(Vec::new()),
            }),
            strategy: self.strategy,
            max_restarts: self.max_restarts,
            window: self.window,
            max_children: self.dynamic,
            children: self.children.into_iter().map(ChildRun::new).collect(),
            phase: Phase::Running,
            deferred: VecDeque::new(),
            restarts: VecDeque::new(),
            ready,
        }
    }

    /// Start every child on `rt`, in order, then supervise them. Waits for
    /// the first generation of every child, so it is refused from inside a
    /// handler — put a supervisor under another with
    /// [`ChildSpec::supervisor`] instead.
    ///
    /// # Errors
    ///
    /// [`StartError`] when a child's factory panics on its first start: the
    /// children started before it are stopped and the supervisor exits.
    pub fn start(self, rt: &Runtime) -> Result<SupervisorHandle, StartError> {
        if crate::runtime::in_actor() {
            return Err(StartError {
                child: self.name,
                reason: "Supervisor::start from inside a handler would block".to_string(),
            });
        }
        let ready = Slot::new();
        let actor = self.into_actor(Some(Arc::clone(&ready)));
        let shared = Arc::clone(&actor.shared);
        let name = shared.name.clone();
        let sup = rt.spawn_opts(actor, Opts::new().name(&name));
        let handle = SupervisorHandle {
            sup,
            shared,
            rt: rt.clone(),
        };
        match await_slot(rt.inner(), &ready, Duration::from_secs(60)) {
            Ok(Ok(())) => Ok(handle),
            Ok(Err(err)) => Err(err),
            Err(err) => Err(StartError {
                child: name,
                reason: format!("no start report: {err}"),
            }),
        }
    }
}

/// A supervisor whose children are added at runtime
/// ([`SupervisorHandle::start_child`]) — one actor per connection, room or
/// session. One-for-one; a child that is not restarted leaves the set.
#[derive(Debug)]
pub struct DynamicSupervisor {
    inner: Supervisor,
}

impl DynamicSupervisor {
    pub fn new(name: &str) -> DynamicSupervisor {
        let mut inner = Supervisor::new(name);
        inner.dynamic = Some(usize::MAX);
        DynamicSupervisor { inner }
    }

    pub fn intensity(mut self, max_restarts: usize, window: Duration) -> DynamicSupervisor {
        self.inner = self.inner.intensity(max_restarts, window);
        self
    }

    /// Refuse new children past `n` (default unlimited).
    pub fn max_children(mut self, n: usize) -> DynamicSupervisor {
        self.inner.dynamic = Some(n);
        self
    }

    pub fn start(self, rt: &Runtime) -> Result<SupervisorHandle, StartError> {
        self.inner.start(rt)
    }
}

/// `n` copies of one child, each owning a share of a key space: route by
/// key with [`Partitions::addr`], so one hot actor becomes `n` (Elixir's
/// `PartitionSupervisor`).
pub struct PartitionSupervisor<A: Actor> {
    name: String,
    partitions: usize,
    factory: Arc<dyn Fn(usize) -> A + Send + Sync>,
    mailbox: usize,
}

impl<A: Actor> fmt::Debug for PartitionSupervisor<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PartitionSupervisor({:?} x{})",
            self.name, self.partitions
        )
    }
}

impl<A: Actor> PartitionSupervisor<A> {
    /// `partitions` children (minimum 1), child `i` built by `factory(i)`.
    pub fn new(
        name: &str,
        partitions: usize,
        factory: impl Fn(usize) -> A + Send + Sync + 'static,
    ) -> PartitionSupervisor<A> {
        PartitionSupervisor {
            name: name.to_string(),
            partitions: partitions.max(1),
            factory: Arc::new(factory),
            mailbox: 1024,
        }
    }

    pub fn mailbox(mut self, cap: usize) -> PartitionSupervisor<A> {
        self.mailbox = cap.max(1);
        self
    }

    pub fn start(self, rt: &Runtime) -> Result<Partitions<A::Msg>, StartError> {
        let mut sup = Supervisor::new(&self.name);
        let mut addrs = Vec::with_capacity(self.partitions);
        for i in 0..self.partitions {
            let factory = Arc::clone(&self.factory);
            let spec = ChildSpec::new(&format!("{}-{i}", self.name), move || factory(i))
                .mailbox(self.mailbox);
            addrs.push(spec.addr());
            sup = sup.child(spec);
        }
        Ok(Partitions {
            addrs,
            handle: sup.start(rt)?,
        })
    }
}

/// The running side of a [`PartitionSupervisor`].
#[derive(Debug)]
pub struct Partitions<M> {
    addrs: Vec<Addr<M>>,
    handle: SupervisorHandle,
}

impl<M: Send + 'static> Partitions<M> {
    /// The partition that owns `key` (SipHash, so attacker-chosen keys
    /// cannot pile onto one partition).
    pub fn addr<K: Hash + ?Sized>(&self, key: &K) -> &Addr<M> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let i = (hasher.finish() % self.addrs.len() as u64) as usize;
        &self.addrs[i]
    }

    pub fn tell<K: Hash + ?Sized>(&self, key: &K, msg: M) -> Result<(), TellError<M>> {
        self.addr(key).tell(msg)
    }

    pub fn ask<K: Hash + ?Sized, R: Send + 'static>(
        &self,
        key: &K,
        make: impl FnOnce(ReplyTo<R>) -> M,
        timeout: Duration,
    ) -> Result<R, AskError> {
        self.addr(key).ask(make, timeout)
    }

    pub fn len(&self) -> usize {
        self.addrs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.addrs.is_empty()
    }

    pub fn handle(&self) -> &SupervisorHandle {
        &self.handle
    }
}

/// A running top-level supervisor. Dropping it asks the supervisor to shut
/// down; [`SupervisorHandle::stop`] also waits for that.
pub struct SupervisorHandle {
    sup: ActorRef<SupervisorMsg>,
    shared: Arc<SupShared>,
    rt: Runtime,
}

impl fmt::Debug for SupervisorHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SupervisorHandle({:?})", self.shared.name)
    }
}

impl SupervisorHandle {
    pub fn status(&self) -> SupervisorStatus {
        let state = match self.shared.state.load(Ordering::Acquire) {
            SUP_RUNNING => SupervisorState::Running,
            SUP_FAILED => SupervisorState::Failed,
            _ => SupervisorState::Stopped,
        };
        SupervisorStatus {
            name: self.shared.name.clone(),
            pid: self.sup.pid(),
            state,
            recent_restarts: self.shared.recent_restarts.load(Ordering::Relaxed) as usize,
            max_restarts: self.shared.max_restarts,
            children: self.shared.children().clone(),
        }
    }

    pub fn pid(&self) -> Pid {
        self.sup.pid()
    }

    /// Dynamic supervisors: start `spec` under supervision and return its
    /// address (usable at once; it resolves once the child is up). `None`
    /// on a static supervisor, or one that has exited.
    pub fn start_child<A: Actor>(&self, spec: ChildSpec<A>) -> Option<Addr<A::Msg>> {
        if !self.shared.dynamic {
            return None;
        }
        let addr = spec.addr();
        self.sup
            .force_tell(SupervisorMsg(Event::Add(Box::new(spec))))
            .ok()?;
        Some(addr)
    }

    /// Ask the supervisor to stop its children (in reverse start order, each
    /// waited for) and exit. Never blocks.
    pub fn shutdown(&self) {
        // Already exited: nothing to ask.
        let _gone = self.sup.force_tell(SupervisorMsg(Event::Shutdown));
    }

    /// Shut down and wait until the supervisor and every child have exited.
    /// From inside a handler it only asks, like [`SupervisorHandle::shutdown`].
    pub fn stop(&self) {
        if crate::runtime::in_actor() {
            self.shutdown();
            return;
        }
        let done = Slot::new();
        let fill = Arc::clone(&done);
        self.sup
            .on_exit(Box::new(move |_pid, _reason| fill.fill(())));
        self.shutdown();
        // Children stop cooperatively; a wedged one holds this up to the
        // timeout, after which the runtime's own shutdown still applies.
        let _waited = await_slot(self.rt.inner(), &done, Duration::from_secs(60));
    }
}

impl Drop for SupervisorHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A child and its run state inside the supervisor.
struct ChildRun {
    spec: Box<dyn Child>,
    running: Option<Started>,
    restarts: u64,
    last_exit: Option<ExitReason>,
    started_once: bool,
}

impl ChildRun {
    fn new(spec: Box<dyn Child>) -> ChildRun {
        ChildRun {
            spec,
            running: None,
            restarts: 0,
            last_exit: None,
            started_once: false,
        }
    }

    fn start(&mut self, ctx: &Ctx<SupervisorActor>) -> Result<(), String> {
        match self.spec.start(ctx) {
            Ok(started) => {
                if self.started_once {
                    self.restarts += 1;
                }
                self.started_once = true;
                self.running = Some(started);
                Ok(())
            }
            Err(reason) => {
                self.last_exit = Some(ExitReason::Crashed(reason.clone()));
                Err(reason)
            }
        }
    }

    fn pid(&self) -> Option<Pid> {
        self.running.as_ref().map(|s| s.pid)
    }

    fn stop(&self) -> Option<Pid> {
        let started = self.running.as_ref()?;
        (started.stop)();
        Some(started.pid)
    }
}

enum Phase {
    Running,
    /// Stopping `waiting` before restarting `range`; then waiting out the
    /// backoff once `delayed`.
    Restarting {
        range: RangeInclusive<usize>,
        waiting: Vec<Pid>,
        backoff: Duration,
        delayed: bool,
    },
    /// Stopping children one at a time, last first; then exiting.
    ShuttingDown {
        reason: ExitReason,
        waiting: Option<Pid>,
    },
}

/// The supervisor process. Built by [`Supervisor`] and
/// [`ChildSpec::supervisor`]; not constructed directly.
pub struct SupervisorActor {
    shared: Arc<SupShared>,
    strategy: Strategy,
    max_restarts: usize,
    window: Duration,
    /// `Some(max)` for a dynamic supervisor.
    max_children: Option<usize>,
    children: Vec<ChildRun>,
    phase: Phase,
    /// Exits that arrived mid-restart, handled once it completes.
    deferred: VecDeque<Event>,
    restarts: VecDeque<Instant>,
    ready: Option<Arc<Slot<Result<(), StartError>>>>,
}

impl fmt::Debug for SupervisorActor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SupervisorActor({:?})", self.shared.name)
    }
}

impl SupervisorActor {
    fn publish(&self) {
        *self.shared.children() = self
            .children
            .iter()
            .map(|c| ChildStatus {
                name: c.spec.name().to_string(),
                pid: c.pid(),
                restarts: c.restarts,
                last_exit: c.last_exit.clone(),
            })
            .collect();
    }

    fn report_ready(&mut self, result: Result<(), StartError>) {
        if let Some(ready) = self.ready.take() {
            ready.fill(result);
        }
    }

    fn find(&self, pid: Pid) -> Option<usize> {
        self.children.iter().position(|c| c.pid() == Some(pid))
    }

    /// One restart event; false once the intensity is exceeded.
    fn count_restart(&mut self) -> bool {
        let now = Instant::now();
        self.restarts.push_back(now);
        while self
            .restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > self.window)
        {
            self.restarts.pop_front();
        }
        self.shared
            .recent_restarts
            .store(self.restarts.len() as u64, Ordering::Relaxed);
        self.restarts.len() <= self.max_restarts
    }

    fn handle_event(&mut self, event: Event, ctx: &mut Ctx<Self>) -> Flow {
        match event {
            Event::ChildExit { pid, reason } => self.on_exit(pid, reason, ctx),
            Event::StartFailed { child, reason } => {
                if !matches!(self.phase, Phase::Running) {
                    self.deferred
                        .push_back(Event::StartFailed { child, reason });
                    return Flow::Continue;
                }
                self.restart_after_exit(child, ExitReason::Crashed(reason), ctx)
            }
            Event::Restart { first, last } => {
                if let Phase::Restarting { delayed: true, .. } = self.phase {
                    return self.start_range(first..=last, ctx);
                }
                Flow::Continue
            }
            Event::Add(spec) => {
                if self
                    .max_children
                    .is_none_or(|max| self.children.len() >= max)
                {
                    return Flow::Continue;
                }
                if !matches!(self.phase, Phase::Running) {
                    self.deferred.push_back(Event::Add(spec));
                    return Flow::Continue;
                }
                let mut run = ChildRun::new(spec);
                let started = run.start(ctx);
                self.children.push(run);
                if let Err(reason) = started {
                    let child = self.children.len() - 1;
                    return self.restart_after_exit(child, ExitReason::Crashed(reason), ctx);
                }
                self.publish();
                Flow::Continue
            }
            Event::Shutdown => self.begin_shutdown(ExitReason::Shutdown),
            Event::Fail(reason) => Flow::Stop(ExitReason::Error(reason)),
        }
    }

    fn on_exit(&mut self, pid: Pid, reason: ExitReason, ctx: &mut Ctx<Self>) -> Flow {
        let found = self.find(pid);
        match &mut self.phase {
            Phase::ShuttingDown { waiting, .. } => {
                if *waiting == Some(pid) {
                    *waiting = None;
                }
                if let Some(i) = found {
                    self.children[i].running = None;
                    self.children[i].last_exit = Some(reason);
                }
                self.continue_shutdown()
            }
            Phase::Restarting { waiting, .. } => {
                let Some(pos) = waiting.iter().position(|p| *p == pid) else {
                    self.deferred.push_back(Event::ChildExit { pid, reason });
                    return Flow::Continue;
                };
                waiting.swap_remove(pos);
                if let Some(i) = found {
                    self.children[i].running = None;
                    self.children[i].last_exit = Some(reason);
                }
                self.after_stops(ctx)
            }
            Phase::Running => {
                let Some(i) = found else {
                    return Flow::Continue;
                };
                self.children[i].running = None;
                self.restart_after_exit(i, reason, ctx)
            }
        }
    }

    fn restart_after_exit(&mut self, i: usize, reason: ExitReason, ctx: &mut Ctx<Self>) -> Flow {
        let restart = match self.children[i].spec.restart() {
            Restart::Permanent => true,
            Restart::Transient => reason.is_abnormal(),
            Restart::Temporary => false,
        };
        self.children[i].last_exit = Some(reason);
        if !restart {
            if self.max_children.is_some() {
                self.children.remove(i);
            }
            self.publish();
            return Flow::Continue;
        }
        if !self.count_restart() {
            self.shared.state.store(SUP_FAILED, Ordering::Release);
            return self.begin_shutdown(ExitReason::Error(
                "reached max restart intensity".to_string(),
            ));
        }
        let last = self.children.len() - 1;
        let range = match (self.max_children, self.strategy) {
            (Some(_), _) | (None, Strategy::OneForOne) => i..=i,
            (None, Strategy::RestForOne) => i..=last,
            (None, Strategy::OneForAll) => 0..=last,
        };
        // Stop the healthy dependents, last first; restart once all are out.
        let waiting = self.children[range.clone()]
            .iter()
            .rev()
            .filter_map(ChildRun::stop)
            .collect();
        self.phase = Phase::Restarting {
            range,
            waiting,
            backoff: self.children[i].spec.backoff(),
            delayed: false,
        };
        self.after_stops(ctx)
    }

    fn after_stops(&mut self, ctx: &mut Ctx<Self>) -> Flow {
        let Phase::Restarting {
            range,
            waiting,
            backoff,
            delayed,
        } = &mut self.phase
        else {
            return Flow::Continue;
        };
        if !waiting.is_empty() || *delayed {
            return Flow::Continue;
        }
        if backoff.is_zero() {
            let range = range.clone();
            return self.start_range(range, ctx);
        }
        *delayed = true;
        let msg = SupervisorMsg(Event::Restart {
            first: *range.start(),
            last: *range.end(),
        });
        ctx.send_after(*backoff, msg);
        Flow::Continue
    }

    fn start_range(&mut self, range: RangeInclusive<usize>, ctx: &mut Ctx<Self>) -> Flow {
        self.phase = Phase::Running;
        for i in range {
            if self.children[i].running.is_some() {
                continue;
            }
            if let Err(reason) = self.children[i].start(ctx) {
                // Counted like any other crash; the rest of the set waits
                // for that restart.
                self.deferred
                    .push_front(Event::StartFailed { child: i, reason });
                break;
            }
        }
        self.publish();
        while matches!(self.phase, Phase::Running) {
            let Some(event) = self.deferred.pop_front() else {
                break;
            };
            if let Flow::Stop(reason) = self.handle_event(event, ctx) {
                return Flow::Stop(reason);
            }
        }
        Flow::Continue
    }

    fn begin_shutdown(&mut self, reason: ExitReason) -> Flow {
        self.phase = Phase::ShuttingDown {
            reason,
            waiting: None,
        };
        self.continue_shutdown()
    }

    fn continue_shutdown(&mut self) -> Flow {
        let Phase::ShuttingDown { reason, waiting } = &mut self.phase else {
            return Flow::Continue;
        };
        if waiting.is_some() {
            return Flow::Continue;
        }
        if let Some(pid) = self.children.iter().rev().find_map(ChildRun::stop) {
            *waiting = Some(pid);
            return Flow::Continue;
        }
        let reason = reason.clone();
        self.publish();
        Flow::Stop(reason)
    }
}

impl Actor for SupervisorActor {
    type Msg = SupervisorMsg;

    fn started(&mut self, ctx: &mut Ctx<Self>) {
        for i in 0..self.children.len() {
            if let Err(reason) = self.children[i].start(ctx) {
                for c in self.children[..i].iter().rev() {
                    c.stop();
                }
                let child = self.children[i].spec.name().to_string();
                self.shared.state.store(SUP_FAILED, Ordering::Release);
                self.publish();
                self.report_ready(Err(StartError {
                    child,
                    reason: reason.clone(),
                }));
                // Exit with the reason; the children were already asked to
                // stop and their exits no longer matter.
                let _dead = ctx.myself().force_tell(SupervisorMsg(Event::Fail(reason)));
                return;
            }
        }
        self.publish();
        self.report_ready(Ok(()));
    }

    fn handle(&mut self, msg: SupervisorMsg, ctx: &mut Ctx<Self>) -> Flow {
        self.handle_event(msg.0, ctx)
    }

    fn stopped(&mut self, reason: &ExitReason, _ctx: &mut Ctx<Self>) {
        // Killed or crashed mid-flight: no orderly stop, but no orphans.
        for c in self.children.iter().rev() {
            c.stop();
        }
        if reason.is_abnormal() {
            self.shared.state.store(SUP_FAILED, Ordering::Release);
        } else {
            // Keeps Failed if the intensity cap already set it.
            let _kept = self.shared.state.compare_exchange(
                SUP_RUNNING,
                SUP_STOPPED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.report_ready(Err(StartError {
            child: self.shared.name.clone(),
            reason: format!("supervisor exited: {reason}"),
        }));
    }
}

#[cfg(test)]
mod tests;
