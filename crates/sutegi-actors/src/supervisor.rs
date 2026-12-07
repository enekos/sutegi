//! OTP-style supervision: restart policies, strategies, and intensity caps.
//!
//! Children are ordinary actors on a [`Runtime`]; the supervisor learns of
//! each exit through an exit hook and matches it to the child by pid, so an
//! exit from a generation it already replaced is simply not found.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::runtime::Inner;
use crate::{Actor, ActorRef, ExitReason, Opts, Pid, Runtime, panic_message, process};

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

/// The current generation's `ActorRef<M>`, type-erased.
type ErasedRef = Arc<dyn Any + Send + Sync>;

struct Started {
    erased: ErasedRef,
    pid: Pid,
    stop: Box<dyn Fn() + Send>,
}

type StartFn =
    Box<dyn FnMut(&Arc<Inner>, &Sender<SupMsg>, &str, usize) -> Result<Started, String> + Send>;

/// A child template: how to build it, when to restart it. Built via
/// [`ChildSpec::new`] + the `restart` / `backoff` / `mailbox` modifiers.
pub struct ChildSpec {
    name: String,
    restart: Restart,
    backoff: Duration,
    mailbox: usize,
    start: StartFn,
}

impl fmt::Debug for ChildSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildSpec")
            .field("name", &self.name)
            .field("restart", &self.restart)
            .finish()
    }
}

impl ChildSpec {
    /// A child named `name`, built fresh by `factory` on every (re)start —
    /// so a restarted child never inherits state from the crashed one.
    pub fn new<A: Actor>(name: &str, factory: impl FnMut() -> A + Send + 'static) -> ChildSpec {
        let mut factory = factory;
        ChildSpec {
            name: name.to_string(),
            restart: Restart::Permanent,
            backoff: Duration::ZERO,
            mailbox: 1024,
            start: Box::new(move |rt, sup, name, mailbox| {
                // A panicking factory is a crash like any other, not the
                // supervisor's death.
                let actor = catch_unwind(AssertUnwindSafe(&mut factory))
                    .map_err(|panic| panic_message(&panic))?;
                let aref = process::spawn(rt, actor, Opts::new().name(name).mailbox(mailbox));
                let sup = sup.clone();
                aref.on_exit(Box::new(move |pid, reason| {
                    // The supervisor may already be gone; nothing to tell.
                    let _gone = sup.send(SupMsg::Exit {
                        pid,
                        reason: reason.clone(),
                    });
                }));
                let pid = aref.pid();
                let stopper = aref.clone();
                Ok(Started {
                    erased: Arc::new(aref),
                    pid,
                    stop: Box::new(move || stopper.stop()),
                })
            }),
        }
    }

    pub fn restart(mut self, restart: Restart) -> ChildSpec {
        self.restart = restart;
        self
    }

    /// Wait this long before restarting the child.
    pub fn backoff(mut self, backoff: Duration) -> ChildSpec {
        self.backoff = backoff;
        self
    }

    /// Mailbox capacity of every generation (default 1024).
    pub fn mailbox(mut self, cap: usize) -> ChildSpec {
        self.mailbox = cap.max(1);
        self
    }
}

/// The part of a child the handle reads: current ref, pid, and history.
struct ChildEntry {
    name: String,
    current: Mutex<Option<(Pid, ErasedRef)>>,
    restarts: AtomicU64,
    last_exit: Mutex<Option<ExitReason>>,
}

impl ChildEntry {
    fn current(&self) -> MutexGuard<'_, Option<(Pid, ErasedRef)>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record_exit(&self, reason: ExitReason) {
        *self.current() = None;
        *self
            .last_exit
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reason);
    }
}

struct Child {
    spec: ChildSpec,
    entry: Arc<ChildEntry>,
    running: Option<(Pid, Box<dyn Fn() + Send>)>,
    started_once: bool,
}

impl Child {
    fn start(&mut self, rt: &Arc<Inner>, sup: &Sender<SupMsg>) -> Result<(), String> {
        let name = self.spec.name.clone();
        let mailbox = self.spec.mailbox;
        match (self.spec.start)(rt, sup, &name, mailbox) {
            Ok(started) => {
                if self.started_once {
                    self.entry.restarts.fetch_add(1, Ordering::Relaxed);
                }
                self.started_once = true;
                *self.entry.current() = Some((started.pid, started.erased));
                self.running = Some((started.pid, started.stop));
                Ok(())
            }
            Err(msg) => {
                self.entry.record_exit(ExitReason::Crashed(msg.clone()));
                Err(msg)
            }
        }
    }
}

/// Why [`Supervisor::start`] failed: a child's factory panicked on its first
/// start (the OTP `init` failure).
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

/// Lifecycle state of a [`Supervisor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorState {
    Running,
    Stopped,
    /// Restart intensity exceeded — every child was shut down and the
    /// supervisor gave up.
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
    pub state: SupervisorState,
    /// Restarts within the current intensity window.
    pub recent_restarts: usize,
    pub max_restarts: usize,
    pub children: Vec<ChildStatus>,
}

const SUP_RUNNING: u8 = 0;
const SUP_STOPPED: u8 = 1;
const SUP_FAILED: u8 = 2;

struct SupShared {
    name: String,
    state: AtomicU8,
    recent_restarts: AtomicU64,
    max_restarts: usize,
    children: Vec<Arc<ChildEntry>>,
}

enum SupMsg {
    Exit { pid: Pid, reason: ExitReason },
    StartFailed { child: usize, reason: String },
    Shutdown,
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
/// let sup = Supervisor::new("pipeline")
///     .child(ChildSpec::new("worker-1", || Worker))
///     .start(&rt)
///     .expect("every child started");
/// assert_eq!(sup.status().state, SupervisorState::Running);
/// assert_eq!(sup.status().children.len(), 1);
/// sup.stop();
/// ```
pub struct Supervisor {
    name: String,
    strategy: Strategy,
    max_restarts: usize,
    window: Duration,
    children: Vec<ChildSpec>,
}

impl fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Supervisor")
            .field("name", &self.name)
            .field("strategy", &self.strategy)
            .field("children", &self.children)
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
        }
    }

    pub fn strategy(mut self, strategy: Strategy) -> Supervisor {
        self.strategy = strategy;
        self
    }

    /// Give up after `max_restarts` within `window`: every child is stopped
    /// and the supervisor enters [`SupervisorState::Failed`].
    pub fn intensity(mut self, max_restarts: usize, window: Duration) -> Supervisor {
        self.max_restarts = max_restarts;
        self.window = window;
        self
    }

    pub fn child(mut self, spec: ChildSpec) -> Supervisor {
        self.children.push(spec);
        self
    }

    /// Start every child on `rt`, in order, then supervise them.
    ///
    /// # Errors
    ///
    /// [`StartError`] when a child's factory panics on its first start: the
    /// children started before it are stopped and the supervisor does not
    /// run.
    pub fn start(self, rt: &Runtime) -> Result<SupervisorHandle, StartError> {
        let (tx, rx) = mpsc::channel::<SupMsg>();
        let entries: Vec<Arc<ChildEntry>> = self
            .children
            .iter()
            .map(|spec| {
                Arc::new(ChildEntry {
                    name: spec.name.clone(),
                    current: Mutex::new(None),
                    restarts: AtomicU64::new(0),
                    last_exit: Mutex::new(None),
                })
            })
            .collect();
        let shared = Arc::new(SupShared {
            name: self.name.clone(),
            state: AtomicU8::new(SUP_RUNNING),
            recent_restarts: AtomicU64::new(0),
            max_restarts: self.max_restarts,
            children: entries.clone(),
        });
        let mut children: Vec<Child> = self
            .children
            .into_iter()
            .zip(entries)
            .map(|(spec, entry)| Child {
                spec,
                entry,
                running: None,
                started_once: false,
            })
            .collect();
        let inner = Arc::clone(rt.inner());
        let mut deferred = VecDeque::new();
        for i in 0..children.len() {
            if let Err(reason) = children[i].start(&inner, &tx) {
                stop_all(&mut children[..i], &rx, &mut deferred);
                shared.state.store(SUP_FAILED, Ordering::Relaxed);
                return Err(StartError {
                    child: children[i].spec.name.clone(),
                    reason,
                });
            }
        }
        let run = Run {
            strategy: self.strategy,
            max_restarts: self.max_restarts,
            window: self.window,
            children,
            rx,
            tx: tx.clone(),
            deferred,
            restarts: VecDeque::new(),
            shared: Arc::clone(&shared),
            rt: inner,
        };
        let state = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name(format!("sup-{}", self.name))
            .spawn(move || {
                // A supervisor bug must not leave the status claiming Running.
                if catch_unwind(AssertUnwindSafe(|| run.run())).is_err() {
                    state.state.store(SUP_FAILED, Ordering::Relaxed);
                }
            })
            .expect("spawn supervisor thread");
        Ok(SupervisorHandle {
            cmd: tx,
            shared,
            join: Mutex::new(Some(join)),
            _rt: rt.clone(),
        })
    }
}

/// A running supervisor. Dropping it asks the supervisor to shut down (its
/// children stop); [`SupervisorHandle::stop`] also waits for that.
pub struct SupervisorHandle {
    cmd: Sender<SupMsg>,
    shared: Arc<SupShared>,
    join: Mutex<Option<JoinHandle<()>>>,
    /// Keeps the runtime the children live on running.
    _rt: Runtime,
}

impl fmt::Debug for SupervisorHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SupervisorHandle({:?})", self.shared.name)
    }
}

impl SupervisorHandle {
    pub fn status(&self) -> SupervisorStatus {
        let state = match self.shared.state.load(Ordering::Relaxed) {
            SUP_RUNNING => SupervisorState::Running,
            SUP_FAILED => SupervisorState::Failed,
            _ => SupervisorState::Stopped,
        };
        SupervisorStatus {
            name: self.shared.name.clone(),
            state,
            recent_restarts: self.shared.recent_restarts.load(Ordering::Relaxed) as usize,
            max_restarts: self.shared.max_restarts,
            children: self
                .shared
                .children
                .iter()
                .map(|e| ChildStatus {
                    name: e.name.clone(),
                    pid: e.current().as_ref().map(|(pid, _)| *pid),
                    restarts: e.restarts.load(Ordering::Relaxed),
                    last_exit: e
                        .last_exit
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone(),
                })
                .collect(),
        }
    }

    /// The current generation of child `name`, if it is running and its
    /// message type is `M`. Re-fetch after a restart: a ref to a crashed
    /// generation is dead.
    pub fn child_ref<M: Send + 'static>(&self, name: &str) -> Option<ActorRef<M>> {
        let entry = self.shared.children.iter().find(|e| e.name == name)?;
        let current = entry.current();
        current.as_ref()?.1.downcast_ref::<ActorRef<M>>().cloned()
    }

    /// Ask the supervisor to stop its children and exit. Never blocks.
    pub fn shutdown(&self) {
        // Already exited (failed or stopped): nothing to ask.
        let _gone = self.cmd.send(SupMsg::Shutdown);
    }

    /// Shut down and wait until every child has stopped.
    pub fn stop(&self) {
        self.shutdown();
        if let Some(join) = self
            .join
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            // The thread catches its own panics; join only waits.
            let _joined = join.join();
        }
    }
}

impl Drop for SupervisorHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Run {
    strategy: Strategy,
    max_restarts: usize,
    window: Duration,
    children: Vec<Child>,
    rx: Receiver<SupMsg>,
    tx: Sender<SupMsg>,
    /// Messages that arrived while waiting for a specific child's exit.
    deferred: VecDeque<SupMsg>,
    restarts: VecDeque<Instant>,
    shared: Arc<SupShared>,
    rt: Arc<Inner>,
}

impl Run {
    fn next(&mut self) -> Option<SupMsg> {
        self.deferred.pop_front().or_else(|| self.rx.recv().ok())
    }

    fn run(mut self) {
        while let Some(msg) = self.next() {
            let (idx, reason) = match msg {
                SupMsg::Shutdown => break,
                SupMsg::StartFailed { child, reason } => (child, ExitReason::Crashed(reason)),
                SupMsg::Exit { pid, reason } => {
                    let Some(idx) = self
                        .children
                        .iter()
                        .position(|c| c.running.as_ref().is_some_and(|(p, _)| *p == pid))
                    else {
                        continue;
                    };
                    self.children[idx].running = None;
                    self.children[idx].entry.record_exit(reason.clone());
                    (idx, reason)
                }
            };
            if !self.rt.accepting() {
                break;
            }
            if !should_restart(self.children[idx].spec.restart, &reason) {
                continue;
            }
            if !self.count_restart() {
                stop_all(&mut self.children, &self.rx, &mut self.deferred);
                self.shared.state.store(SUP_FAILED, Ordering::Relaxed);
                return;
            }
            let backoff = self.children[idx].spec.backoff;
            if !backoff.is_zero() {
                std::thread::sleep(backoff);
            }
            let last = self.children.len() - 1;
            let range = match self.strategy {
                Strategy::OneForOne => idx..=idx,
                Strategy::RestForOne => idx..=last,
                Strategy::OneForAll => 0..=last,
            };
            // Stop dependents (reverse order), then restart in start order.
            stop_all(
                &mut self.children[range.clone()],
                &self.rx,
                &mut self.deferred,
            );
            for i in range {
                if let Err(reason) = self.children[i].start(&self.rt, &self.tx) {
                    // Counted like any other crash; the rest of the set
                    // waits for that restart.
                    self.deferred
                        .push_back(SupMsg::StartFailed { child: i, reason });
                    break;
                }
            }
        }
        stop_all(&mut self.children, &self.rx, &mut self.deferred);
        self.shared.state.store(SUP_STOPPED, Ordering::Relaxed);
    }

    /// Record one restart event; false once the intensity is exceeded.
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
}

fn should_restart(policy: Restart, reason: &ExitReason) -> bool {
    match policy {
        Restart::Permanent => true,
        Restart::Transient => reason.is_abnormal(),
        Restart::Temporary => false,
    }
}

/// Stop running children in reverse order, waiting for each exit; other
/// messages that arrive meanwhile are kept for later.
fn stop_all(children: &mut [Child], rx: &Receiver<SupMsg>, deferred: &mut VecDeque<SupMsg>) {
    for child in children.iter_mut().rev() {
        let Some((pid, stop)) = child.running.take() else {
            continue;
        };
        stop();
        let mut reason = ExitReason::Shutdown;
        if let Some(pos) = deferred
            .iter()
            .position(|m| matches!(m, SupMsg::Exit { pid: p, .. } if *p == pid))
        {
            if let Some(SupMsg::Exit { reason: r, .. }) = deferred.remove(pos) {
                reason = r;
            }
        } else {
            while let Ok(msg) = rx.recv() {
                match msg {
                    SupMsg::Exit { pid: p, reason: r } if p == pid => {
                        reason = r;
                        break;
                    }
                    other => deferred.push_back(other),
                }
            }
        }
        child.entry.record_exit(reason);
    }
}

#[cfg(test)]
mod tests;
