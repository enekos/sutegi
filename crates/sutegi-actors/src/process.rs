//! One actor process: its mailbox, its scheduling state, and the turn that
//! runs it on a worker.
//!
//! Scheduling state (`sched`) guarantees at most one worker runs an actor:
//!
//! ```text
//!   IDLE --tell--> SCHEDULED --worker--> RUNNING --queue empty--> IDLE
//!                      ^                    |  \--tell--> NOTIFIED
//!                      +---- more work / NOTIFIED ----------+
//!   any --exit--> DEAD
//! ```
//!
//! A sender pushes first, then notifies. A runner whose batch came back short
//! saw an empty channel, so any message it missed was pushed after that look
//! and its sender's notify finds the actor RUNNING (marking it NOTIFIED,
//! which fails the runner's RUNNING -> IDLE CAS) or IDLE (and schedules it):
//! no lost wake-ups.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use crate::mailbox::{Mailbox, Push, Signal};
use crate::reply::{ReplyTo, Slot};
use crate::runtime::{Inner, Place, Runnable};
use crate::{
    Actor, ActorState, ActorStatus, AskError, ExitReason, Flow, Opts, Pid, TellError, panic_message,
};

const IDLE: u8 = 0;
const SCHEDULED: u8 = 1;
const RUNNING: u8 = 2;
const NOTIFIED: u8 = 3;
const DEAD: u8 = 4;

/// Runs once with the dead actor's pid and final reason.
pub(crate) type ExitHook = Box<dyn FnOnce(Pid, &ExitReason) + Send>;

#[derive(Default)]
struct ExitState {
    hooks: Vec<ExitHook>,
    reason: Option<ExitReason>,
}

struct Live<A: Actor> {
    actor: A,
    ctx: Ctx<A>,
    batch: VecDeque<A::Msg>,
    signals: VecDeque<Signal>,
    started: bool,
}

pub(crate) struct Process<A: Actor> {
    pid: Pid,
    name: Option<Arc<str>>,
    sched: AtomicU8,
    mailbox: Mailbox<A::Msg>,
    /// Only the runner touches this (the `sched` protocol makes it
    /// exclusive), so the lock is never contended; it exists to hand `&mut`
    /// across threads without `unsafe`.
    live: Mutex<Option<Live<A>>>,
    messages: AtomicU64,
    exit: Mutex<ExitState>,
    rt: Arc<Inner>,
    me: Weak<Process<A>>,
}

/// The typed sending side of a process, what [`ActorRef`] holds.
pub(crate) trait Endpoint<M>: Send + Sync {
    fn tell(&self, msg: M) -> Result<(), TellError<M>>;
    fn signal(&self, signal: Signal);
    fn pid(&self) -> Pid;
    fn status(&self) -> ActorStatus;
    fn alive(&self) -> bool;
    fn rt(&self) -> &Arc<Inner>;
    fn on_exit(&self, hook: ExitHook);
}

pub(crate) fn spawn<A: Actor>(rt: &Arc<Inner>, actor: A, opts: Opts) -> ActorRef<A::Msg> {
    let pid = rt.next_pid();
    let process = Arc::new_cyclic(|me: &Weak<Process<A>>| Process {
        pid,
        name: opts.name,
        sched: AtomicU8::new(SCHEDULED),
        mailbox: Mailbox::new(opts.mailbox),
        live: Mutex::new(Some(Live {
            actor,
            ctx: Ctx {
                me: me.clone(),
                pid,
                rt: Arc::clone(rt),
            },
            batch: VecDeque::new(),
            signals: VecDeque::new(),
            started: false,
        })),
        messages: AtomicU64::new(0),
        exit: Mutex::new(ExitState::default()),
        rt: Arc::clone(rt),
        me: me.clone(),
    });
    rt.register(process.clone());
    if !rt.accepting() {
        process.mailbox.signal(Signal::Stop(ExitReason::Shutdown));
    }
    rt.schedule(process.clone(), Place::Back);
    ActorRef { proc: process }
}

impl<A: Actor> Process<A> {
    /// Poison policy: recover. Handlers run under `catch_unwind`, so the
    /// guard is never held across a panic that escapes.
    fn live(&self) -> MutexGuard<'_, Option<Live<A>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self, place: Place) {
        let mut state = self.sched.load(Ordering::Acquire);
        loop {
            let next = match state {
                IDLE => SCHEDULED,
                RUNNING => NOTIFIED,
                _ => return,
            };
            match self
                .sched
                .compare_exchange(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if next == SCHEDULED
                        && let Some(me) = self.me.upgrade()
                    {
                        self.rt.schedule(me, place);
                    }
                    return;
                }
                Err(actual) => state = actual,
            }
        }
    }

    fn terminate(&self, live: Live<A>, reason: ExitReason) {
        let Live {
            mut actor,
            mut ctx,
            batch,
            ..
        } = live;
        let _stopped = catch_unwind(AssertUnwindSafe(|| actor.stopped(&reason, &mut ctx)));
        self.sched.store(DEAD, Ordering::Release);
        let undelivered = self.mailbox.close();
        // Dropping user values may panic; that must not skip the exit hooks.
        let _dropped = catch_unwind(AssertUnwindSafe(move || {
            drop(batch);
            drop(undelivered);
            drop(actor);
            drop(ctx);
        }));
        self.rt.unregister(self.pid);
        let hooks = {
            let mut exit = self.exit.lock().unwrap_or_else(PoisonError::into_inner);
            exit.reason = Some(reason.clone());
            std::mem::take(&mut exit.hooks)
        };
        for hook in hooks {
            let _hooked = catch_unwind(AssertUnwindSafe(|| hook(self.pid, &reason)));
        }
    }
}

impl<A: Actor> Runnable for Process<A> {
    fn run(self: Arc<Self>, rt: &Arc<Inner>) {
        self.sched.store(RUNNING, Ordering::Release);
        let mut guard = self.live();
        let Some(live) = guard.as_mut() else {
            self.sched.store(DEAD, Ordering::Release);
            return;
        };
        let Live {
            actor,
            ctx,
            batch,
            signals,
            started,
        } = live;
        let mut exit = None;
        if !*started {
            *started = true;
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| actor.started(ctx))) {
                exit = Some(ExitReason::Crashed(panic_message(&panic)));
            }
        }
        let mut handled = 0;
        let mut took = 0;
        if exit.is_none() {
            self.mailbox.take(batch, signals, rt.budget());
            took = batch.len();
            if let Some(Signal::Stop(reason)) = signals.pop_front() {
                exit = Some(reason);
            }
            signals.clear();
        }
        while exit.is_none() {
            // Signals overtake queued messages, even ones already batched.
            if handled > 0 {
                self.mailbox.take_signals(signals);
                if let Some(Signal::Stop(reason)) = signals.pop_front() {
                    exit = Some(reason);
                    break;
                }
            }
            let Some(msg) = batch.pop_front() else {
                break;
            };
            handled += 1;
            match catch_unwind(AssertUnwindSafe(|| actor.handle(msg, ctx))) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Stop(reason)) => exit = Some(reason),
                Err(panic) => exit = Some(ExitReason::Crashed(panic_message(&panic))),
            }
        }
        self.messages.fetch_add(handled as u64, Ordering::Relaxed);
        if let Some(reason) = exit {
            let live = guard.take().expect("live actor checked above");
            drop(guard);
            self.terminate(live, reason);
            return;
        }
        drop(guard);
        self.mailbox.release(handled);
        // A short batch means the channel was empty when we looked; anything
        // sent since then notifies us (NOTIFIED below, or IDLE -> SCHEDULED).
        if took == rt.budget() || self.mailbox.has_signals() {
            self.sched.store(SCHEDULED, Ordering::Release);
            rt.schedule(self, Place::Back);
            return;
        }
        if self
            .sched
            .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // NOTIFIED: a message landed after `take` looked.
            self.sched.store(SCHEDULED, Ordering::Release);
            rt.schedule(self, Place::Back);
        }
    }

    fn pid(&self) -> Pid {
        self.pid
    }

    fn status(&self) -> ActorStatus {
        let state = match self.sched.load(Ordering::Relaxed) {
            IDLE => ActorState::Idle,
            SCHEDULED => ActorState::Scheduled,
            _ => ActorState::Running,
        };
        ActorStatus {
            pid: self.pid,
            name: self.name.as_deref().map(str::to_string),
            state,
            mailbox_len: self.mailbox.len(),
            mailbox_cap: self.mailbox.cap(),
            messages: self.messages.load(Ordering::Relaxed),
        }
    }

    fn shutdown(&self) {
        Endpoint::signal(self, Signal::Stop(ExitReason::Shutdown));
    }
}

impl<A: Actor> Endpoint<A::Msg> for Process<A> {
    fn tell(&self, msg: A::Msg) -> Result<(), TellError<A::Msg>> {
        match self.mailbox.push(msg) {
            Push::Accepted => {
                self.notify(Place::Next);
                Ok(())
            }
            Push::Full(msg) => Err(TellError::Full(msg)),
            Push::Closed(msg) => Err(TellError::Dead(msg)),
        }
    }

    fn signal(&self, signal: Signal) {
        if self.mailbox.signal(signal) {
            self.notify(Place::Back);
        }
    }

    fn pid(&self) -> Pid {
        self.pid
    }

    fn status(&self) -> ActorStatus {
        Runnable::status(self)
    }

    fn alive(&self) -> bool {
        self.sched.load(Ordering::Acquire) != DEAD
    }

    fn rt(&self) -> &Arc<Inner> {
        &self.rt
    }

    fn on_exit(&self, hook: ExitHook) {
        let mut exit = self.exit.lock().unwrap_or_else(PoisonError::into_inner);
        match exit.reason.clone() {
            Some(reason) => {
                drop(exit);
                hook(self.pid, &reason);
            }
            None => exit.hooks.push(hook),
        }
    }
}

/// A handle to a live actor. Cheap to clone; every clone may `tell` / `ask`.
/// Handles do not keep an actor alive: it runs until it stops, crashes, or
/// is stopped. Equality and hashing go by [`Pid`].
pub struct ActorRef<M> {
    proc: Arc<dyn Endpoint<M>>,
}

impl<M> Clone for ActorRef<M> {
    fn clone(&self) -> ActorRef<M> {
        ActorRef {
            proc: Arc::clone(&self.proc),
        }
    }
}

impl<M> PartialEq for ActorRef<M> {
    fn eq(&self, other: &ActorRef<M>) -> bool {
        self.proc.pid() == other.proc.pid()
    }
}

impl<M> Eq for ActorRef<M> {}

impl<M> std::hash::Hash for ActorRef<M> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.proc.pid().hash(state);
    }
}

impl<M> std::fmt::Debug for ActorRef<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ActorRef({})", self.proc.pid())
    }
}

impl<M: Send + 'static> ActorRef<M> {
    /// Cast: queue `msg` and return. A full mailbox or a dead actor hands the
    /// message back in the error.
    pub fn tell(&self, msg: M) -> Result<(), TellError<M>> {
        self.proc.tell(msg)
    }

    /// Call: `make` wraps a [`ReplyTo`] into a message; wait up to `timeout`
    /// for the reply. Fails fast with [`AskError::NoReply`] if the actor
    /// drops the token (or dies holding it).
    ///
    /// Blocks the calling thread. From inside an actor on the same runtime
    /// that holds a scheduler thread for the duration — on a one-worker
    /// runtime, asking an actor that needs that worker times out.
    pub fn ask<R: Send + 'static>(
        &self,
        make: impl FnOnce(ReplyTo<R>) -> M,
        timeout: Duration,
    ) -> Result<R, AskError> {
        let slot = Slot::new();
        self.tell(make(ReplyTo::new(Arc::clone(&slot))))
            .map_err(|err| match err {
                TellError::Full(_) => AskError::Full,
                TellError::Dead(_) => AskError::Dead,
            })?;
        let rt = self.proc.rt();
        if rt.is_deterministic() {
            loop {
                if let Some(result) = slot.try_take() {
                    return result;
                }
                if !rt.step() {
                    return slot.try_take().unwrap_or(Err(AskError::Timeout));
                }
            }
        }
        rt.spill_next();
        slot.wait(timeout)
    }

    /// Stop the actor with [`ExitReason::Shutdown`] after its current
    /// message. Messages still queued are dropped (pending asks fail with
    /// [`AskError::NoReply`]). Never blocks.
    pub fn stop(&self) {
        self.proc.signal(Signal::Stop(ExitReason::Shutdown));
    }

    /// Like [`ActorRef::stop`] with [`ExitReason::Killed`].
    pub fn kill(&self) {
        self.proc.signal(Signal::Stop(ExitReason::Killed));
    }

    pub fn pid(&self) -> Pid {
        self.proc.pid()
    }

    pub fn status(&self) -> ActorStatus {
        self.proc.status()
    }

    pub fn is_alive(&self) -> bool {
        self.proc.alive()
    }

    /// Run `hook` once when the actor exits (at once if it already has).
    pub(crate) fn on_exit(&self, hook: ExitHook) {
        self.proc.on_exit(hook);
    }
}

/// An actor's view of itself and its runtime, passed to every callback.
pub struct Ctx<A: Actor> {
    me: Weak<Process<A>>,
    pid: Pid,
    rt: Arc<Inner>,
}

impl<A: Actor> std::fmt::Debug for Ctx<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ctx({})", self.pid)
    }
}

impl<A: Actor> Ctx<A> {
    /// A handle to this actor, e.g. to hand to another actor for replies.
    pub fn myself(&self) -> ActorRef<A::Msg> {
        let process = self
            .me
            .upgrade()
            .expect("an actor is in the live table while its callbacks run");
        ActorRef { proc: process }
    }

    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Spawn an actor on this actor's runtime.
    pub fn spawn<B: Actor>(&self, actor: B) -> ActorRef<B::Msg> {
        spawn(&self.rt, actor, Opts::default())
    }

    pub fn spawn_opts<B: Actor>(&self, actor: B, opts: Opts) -> ActorRef<B::Msg> {
        spawn(&self.rt, actor, opts)
    }
}
