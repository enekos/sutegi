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

use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use crate::mailbox::{Mailbox, Push, Signal};
use crate::reply::{Deliver, ReplyTo, Slot};
use crate::runtime::{Inner, Place, Runnable};
use crate::timers::TimerRef;
use crate::{
    Actor, ActorState, ActorStatus, AskError, Down, ExitReason, Flow, MonitorRef, Opts, Pid,
    TellError, panic_message,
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
    /// Bumped by every turn that handled a message; an idle timer only
    /// fires if none has since it was armed, and fires once per quiet
    /// spell (it stays `armed` until the next message).
    idle_gen: u64,
    /// The generation the pending idle timer was armed for.
    armed: Option<u64>,
}

/// What one turn did, and how it ended.
#[derive(Default)]
struct Turn {
    took: usize,
    handled: usize,
    hibernate: bool,
    exit: Option<ExitReason>,
}

impl Turn {
    fn follow(&mut self, flow: std::thread::Result<Flow>) {
        match flow {
            Ok(Flow::Continue) => {}
            Ok(Flow::Hibernate) => self.hibernate = true,
            Ok(Flow::Stop(reason)) => self.exit = Some(reason),
            Err(panic) => self.exit = Some(ExitReason::Crashed(panic_message(&panic))),
        }
    }
}

impl<A: Actor> Live<A> {
    /// Act on queued signals: a stop ends the turn; an idle timer that is
    /// still current runs `Actor::idle`.
    fn apply_signals(&mut self, turn: &mut Turn) {
        while let Some(signal) = self.signals.pop_front() {
            match signal {
                Signal::Stop(reason) => {
                    turn.exit = Some(reason);
                    self.signals.clear();
                    return;
                }
                Signal::Link { from, link } => {
                    self.ctx.links.insert(from, link);
                }
                Signal::Exit { from, reason, link } => {
                    self.ctx.links.remove(&from);
                    if !link.load(Ordering::Acquire) {
                        continue;
                    }
                    if self.ctx.trap_exits {
                        let Live { actor, ctx, .. } = self;
                        let flow =
                            catch_unwind(AssertUnwindSafe(|| actor.exit_signal(from, reason, ctx)));
                        turn.follow(flow);
                    } else if reason != ExitReason::Normal {
                        turn.exit = Some(ExitReason::Linked {
                            pid: from,
                            reason: Box::new(reason),
                        });
                    }
                    if turn.exit.is_some() {
                        self.signals.clear();
                        return;
                    }
                }
                Signal::Down(down) => {
                    if !down.monitor.is_active() {
                        continue;
                    }
                    down.monitor.demonitor();
                    let Live { actor, ctx, .. } = self;
                    let flow = catch_unwind(AssertUnwindSafe(|| actor.down(down, ctx)));
                    turn.follow(flow);
                    if turn.exit.is_some() {
                        self.signals.clear();
                        return;
                    }
                }
                Signal::Idle(generation) => {
                    if self.armed != Some(generation) || generation != self.idle_gen {
                        continue;
                    }
                    let Live { actor, ctx, .. } = self;
                    let flow = catch_unwind(AssertUnwindSafe(|| actor.idle(ctx)));
                    turn.follow(flow);
                    if turn.exit.is_some() {
                        self.signals.clear();
                        return;
                    }
                }
            }
        }
    }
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
    long_turns: AtomicU64,
    blocking: bool,
    exit: Mutex<ExitState>,
    rt: Arc<Inner>,
    me: Weak<Process<A>>,
}

/// The typed sending side of a process, what [`ActorRef`] holds.
pub(crate) trait Endpoint<M>: Send + Sync {
    fn tell(&self, msg: M) -> Result<(), TellError<M>>;
    /// Tell past the mailbox capacity (timers, `request` outcomes).
    fn force_tell(&self, msg: M) -> Result<(), TellError<M>>;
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
                idle_timeout: None,
                trap_exits: false,
                links: HashMap::new(),
            },
            batch: VecDeque::new(),
            signals: VecDeque::new(),
            started: false,
            idle_gen: 0,
            armed: None,
        })),
        messages: AtomicU64::new(0),
        long_turns: AtomicU64::new(0),
        blocking: opts.blocking,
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

    fn arm_idle(&self, after: Duration, generation: u64) {
        if let Some(live) = self.live().as_mut() {
            live.armed = Some(generation);
        }
        let me = self.me.clone();
        self.rt.timers().after(
            after,
            Box::new(move || {
                if let Some(me) = me.upgrade() {
                    Endpoint::signal(&*me, Signal::Idle(generation));
                }
            }),
        );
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
        let mut turn = Turn::default();
        if !live.started {
            live.started = true;
            let Live { actor, ctx, .. } = live;
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| actor.started(ctx))) {
                turn.exit = Some(ExitReason::Crashed(panic_message(&panic)));
            }
        }
        if turn.exit.is_none() {
            self.mailbox
                .take(&mut live.batch, &mut live.signals, rt.budget());
            turn.took = live.batch.len();
            live.apply_signals(&mut turn);
        }
        while turn.exit.is_none() {
            // Signals overtake queued messages, even ones already batched.
            if turn.handled > 0 && self.mailbox.has_signals() {
                self.mailbox.take_signals(&mut live.signals);
                live.apply_signals(&mut turn);
                if turn.exit.is_some() {
                    break;
                }
            }
            let Some(msg) = live.batch.pop_front() else {
                break;
            };
            turn.handled += 1;
            let Live { actor, ctx, .. } = live;
            let flow = catch_unwind(AssertUnwindSafe(|| actor.handle(msg, ctx)));
            turn.follow(flow);
        }
        self.messages
            .fetch_add(turn.handled as u64, Ordering::Relaxed);
        if let Some(reason) = turn.exit {
            let live = guard.take().expect("live actor checked above");
            drop(guard);
            self.terminate(live, reason);
            return;
        }
        if turn.handled > 0 {
            live.idle_gen += 1;
        }
        if turn.hibernate {
            live.batch = VecDeque::new();
            live.signals = VecDeque::new();
            self.mailbox.shrink();
        }
        let idle_timer = live
            .ctx
            .idle_timeout
            .filter(|_| live.armed != Some(live.idle_gen))
            .map(|after| (after, live.idle_gen));
        drop(guard);
        self.mailbox.release(turn.handled);
        // A short batch means the queue was empty when we looked; anything
        // sent since then notifies us (NOTIFIED below, or IDLE -> SCHEDULED).
        if turn.took == rt.budget() || self.mailbox.has_signals() {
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
            return;
        }
        if let Some((after, generation)) = idle_timer {
            self.arm_idle(after, generation);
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
            long_turns: self.long_turns.load(Ordering::Relaxed),
            blocking: self.blocking,
        }
    }

    fn shutdown(&self) {
        Endpoint::signal(self, Signal::Stop(ExitReason::Shutdown));
    }

    fn signal(&self, signal: Signal) {
        Endpoint::signal(self, signal);
    }

    fn on_exit(&self, hook: ExitHook) {
        Endpoint::on_exit(self, hook);
    }

    fn is_blocking(&self) -> bool {
        self.blocking
    }

    fn note_long_turn(&self) {
        self.long_turns.fetch_add(1, Ordering::Relaxed);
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

    fn force_tell(&self, msg: A::Msg) -> Result<(), TellError<A::Msg>> {
        match self.mailbox.push_force(msg) {
            Push::Accepted => {
                self.notify(Place::Next);
                Ok(())
            }
            Push::Full(msg) | Push::Closed(msg) => Err(TellError::Dead(msg)),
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

/// Wait for `slot` from a plain thread; on a deterministic runtime, drive it
/// until the slot fills or nothing is runnable (then `Timeout`).
pub(crate) fn await_slot<R>(
    rt: &Arc<Inner>,
    slot: &Slot<R>,
    timeout: Duration,
) -> Result<R, AskError> {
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
    slot.wait(timeout)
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
    /// Blocks the calling thread, so it is refused from inside a handler
    /// with [`AskError::WouldBlock`]: a blocked handler holds a scheduler
    /// thread. Handlers use [`Ctx::request`], which delivers the reply as a
    /// message instead.
    pub fn ask<R: Send + 'static>(
        &self,
        make: impl FnOnce(ReplyTo<R>) -> M,
        timeout: Duration,
    ) -> Result<R, AskError> {
        if crate::runtime::in_actor() {
            return Err(AskError::WouldBlock);
        }
        let slot = Slot::new();
        self.tell(make(ReplyTo::new(Arc::clone(&slot))))
            .map_err(|err| match err {
                TellError::Full(_) => AskError::Full,
                TellError::Dead(_) => AskError::Dead,
            })?;
        await_slot(self.proc.rt(), &slot, timeout)
    }

    /// Tell past the mailbox capacity (internal messages a process arranged).
    pub(crate) fn force_tell(&self, msg: M) -> Result<(), TellError<M>> {
        self.proc.force_tell(msg)
    }

    /// Tell past the mailbox capacity — for control messages (a close, a
    /// cancel) that must not be refused by a mailbox full of ordinary work.
    /// The caller bounds how many it sends; only `Dead` can come back.
    pub fn tell_control(&self, msg: M) -> Result<(), TellError<M>> {
        self.proc.force_tell(msg)
    }

    /// Stop the actor with [`ExitReason::Shutdown`] after its current
    /// message. Messages still queued are dropped (pending asks fail with
    /// [`AskError::NoReply`]). Never blocks.
    pub fn stop(&self) {
        self.proc.signal(Signal::Stop(ExitReason::Shutdown));
    }

    /// Deliver `msg` after `delay`. Timer messages bypass the mailbox
    /// capacity; cancel with the returned [`TimerRef`].
    pub fn send_after(&self, delay: Duration, msg: M) -> TimerRef {
        let to = self.clone();
        self.proc.rt().timers().after(
            delay,
            Box::new(move || {
                // A dead target simply misses its timer.
                let _dead = to.proc.force_tell(msg);
            }),
        )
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
    idle_timeout: Option<Duration>,
    trap_exits: bool,
    /// Live links; clearing a flag is how `unlink` disarms both hooks.
    links: HashMap<Pid, Arc<AtomicBool>>,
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

    /// Deliver `msg` to this actor after `delay` (`Process.send_after`).
    pub fn send_after(&self, delay: Duration, msg: A::Msg) -> TimerRef {
        self.myself().send_after(delay, msg)
    }

    /// Call `Actor::idle` once no message has arrived for `after` — reset
    /// by every turn, like a GenServer timeout. `None` turns it off.
    pub fn set_idle_timeout(&mut self, after: Option<Duration>) {
        self.idle_timeout = after;
    }

    /// Ask `to` without blocking: the outcome — the reply, or why there is
    /// none (`Full`, `Dead`, `NoReply`, `Timeout`) — comes back as a message
    /// built by `wrap`, exactly once. The `gen_server:send_request` pattern.
    pub fn request<M, R>(
        &self,
        to: &ActorRef<M>,
        make: impl FnOnce(ReplyTo<R>) -> M,
        timeout: Duration,
        wrap: impl FnOnce(Result<R, AskError>) -> A::Msg + Send + 'static,
    ) where
        M: Send + 'static,
        R: Send + 'static,
    {
        let me = self.myself();
        let deliver = Deliver::new(move |outcome| {
            // A dead requester has nobody to tell.
            let _dead = me.proc.force_tell(wrap(outcome));
        });
        let timer = self.rt.timers().after(
            timeout,
            Box::new({
                let deliver = Arc::clone(&deliver);
                move || deliver.fire(Err(AskError::Timeout))
            }),
        );
        let cancel = timer.clone();
        let guarded = Deliver::new({
            let deliver = Arc::clone(&deliver);
            move |outcome| {
                cancel.cancel();
                deliver.fire(outcome);
            }
        });
        if let Err(err) = to.tell(make(ReplyTo::deliver(Arc::clone(&guarded)))) {
            let failure = if err.is_full() {
                AskError::Full
            } else {
                AskError::Dead
            };
            // Report the send failure before the returned message drops its
            // ReplyTo, which would otherwise report NoReply first.
            guarded.fire(Err(failure));
            drop(err);
        }
    }

    /// Link to `pid`: when either exits, the other gets an exit signal. An
    /// abnormal exit stops a non-trapping linked actor with
    /// [`ExitReason::Linked`]; a trapping one gets [`Actor::exit_signal`].
    /// Linking to a pid that is gone signals [`ExitReason::NoProc`].
    pub fn link(&mut self, pid: Pid) {
        let linked = self
            .links
            .get(&pid)
            .is_some_and(|flag| flag.load(Ordering::Acquire));
        if pid == self.pid || linked {
            return;
        }
        let flag = Arc::new(AtomicBool::new(true));
        self.links.insert(pid, Arc::clone(&flag));
        let me = self.me.clone();
        let to_me = {
            let flag = Arc::clone(&flag);
            move |from: Pid, reason: &ExitReason| {
                if flag.load(Ordering::Acquire)
                    && let Some(me) = me.upgrade()
                {
                    Endpoint::signal(
                        &*me,
                        Signal::Exit {
                            from,
                            reason: reason.clone(),
                            link: flag,
                        },
                    );
                }
            }
        };
        let Some(other) = self.rt.lookup(pid) else {
            to_me(pid, &ExitReason::NoProc);
            return;
        };
        other.on_exit(Box::new(to_me));
        other.signal(Signal::Link {
            from: self.pid,
            link: Arc::clone(&flag),
        });
        let other = Arc::downgrade(&other);
        let my_pid = self.pid;
        if let Some(me) = self.me.upgrade() {
            Endpoint::on_exit(
                &*me,
                Box::new(move |_pid, reason| {
                    if flag.load(Ordering::Acquire)
                        && let Some(other) = other.upgrade()
                    {
                        other.signal(Signal::Exit {
                            from: my_pid,
                            reason: reason.clone(),
                            link: flag,
                        });
                    }
                }),
            );
        }
    }

    /// Remove a link in both directions; a signal already in flight is
    /// dropped too.
    pub fn unlink(&mut self, pid: Pid) {
        if let Some(flag) = self.links.remove(&pid) {
            flag.store(false, Ordering::Release);
        }
    }

    /// Spawn an actor on this runtime, linked to this one.
    pub fn spawn_link<B: Actor>(&mut self, actor: B) -> ActorRef<B::Msg> {
        let child = spawn(&self.rt, actor, Opts::default());
        self.link(child.pid());
        child
    }

    /// Turn exit signals from linked processes into [`Actor::exit_signal`]
    /// calls instead of exits (`process_flag(trap_exit, true)`).
    pub fn trap_exits(&mut self, trap: bool) {
        self.trap_exits = trap;
    }

    /// Watch `pid`: when it exits, [`Actor::down`] gets a [`Down`] with its
    /// reason ([`ExitReason::NoProc`] if it was already gone). One-way and
    /// stackable, unlike a link.
    pub fn monitor(&self, pid: Pid) -> MonitorRef {
        let monitor = MonitorRef::new(self.rt.next_ref());
        let me = self.me.clone();
        let watch = monitor.clone();
        let deliver = move |pid: Pid, reason: &ExitReason| {
            if watch.is_active()
                && let Some(me) = me.upgrade()
            {
                Endpoint::signal(
                    &*me,
                    Signal::Down(Down {
                        monitor: watch,
                        pid,
                        reason: reason.clone(),
                    }),
                );
            }
        };
        match self.rt.lookup(pid) {
            Some(target) => target.on_exit(Box::new(deliver)),
            None => deliver(pid, &ExitReason::NoProc),
        }
        monitor
    }

    pub(crate) fn inner(&self) -> &Arc<Inner> {
        &self.rt
    }

    /// Run `job` on the blocking pool and get its result back as a message
    /// built by `wrap` — `Err` carries the panic message if `job` panicked.
    /// The way to do one blocking call from an ordinary actor.
    pub fn spawn_blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
        wrap: impl FnOnce(Result<T, String>) -> A::Msg + Send + 'static,
    ) {
        let me = self.myself();
        self.rt.spawn_blocking(Box::new(move || {
            let outcome = catch_unwind(AssertUnwindSafe(job)).map_err(|p| panic_message(&p));
            // A requester that exited has nobody to tell.
            let _dead = me.proc.force_tell(wrap(outcome));
        }));
    }

    /// Spawn an actor on this actor's runtime.
    pub fn spawn<B: Actor>(&self, actor: B) -> ActorRef<B::Msg> {
        spawn(&self.rt, actor, Opts::default())
    }

    pub fn spawn_opts<B: Actor>(&self, actor: B, opts: Opts) -> ActorRef<B::Msg> {
        spawn(&self.rt, actor, opts)
    }
}
