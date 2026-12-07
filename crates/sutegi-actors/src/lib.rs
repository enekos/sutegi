#![forbid(unsafe_code)]
//! Actors on an M:N scheduler: many isolated, typed processes multiplexed
//! over a few threads — the BEAM's process model with Rust ownership, zero
//! third-party deps, no async runtime.
//!
//! An [`Actor`] owns its state outright and handles one message at a time
//! through `handle`, which runs to completion on a [`Runtime`] worker and
//! returns a [`Flow`]. Other code holds an [`ActorRef`] and talks to it by
//! message: [`ActorRef::tell`] (cast, against a bounded mailbox that fails
//! fast when full) or [`ActorRef::ask`] (call, with a timeout). A panic in a
//! callback kills that actor only and is reported as
//! [`ExitReason::Crashed`]; a [`Supervisor`] restarts it with fresh state.
//!
//! Handlers must not block for long: a blocked handler holds a scheduler
//! thread. Keep blocking I/O out of `handle`, or give the runtime enough
//! workers to absorb it.
//!
//! ```
//! use sutegi_actors::{Actor, Ctx, Flow, ReplyTo, Runtime};
//! use std::time::Duration;
//!
//! struct Counter { n: u64 }
//!
//! enum Msg { Bump, Get(ReplyTo<u64>) }
//!
//! impl Actor for Counter {
//!     type Msg = Msg;
//!     fn handle(&mut self, msg: Msg, _ctx: &mut Ctx<Self>) -> Flow {
//!         match msg {
//!             Msg::Bump => self.n += 1,
//!             Msg::Get(reply) => reply.reply(self.n),
//!         }
//!         Flow::Continue
//!     }
//! }
//!
//! let rt = Runtime::new();
//! let counter = rt.spawn(Counter { n: 0 });
//! counter.tell(Msg::Bump).unwrap();
//! counter.tell(Msg::Bump).unwrap();
//! assert_eq!(counter.ask(Msg::Get, Duration::from_secs(1)).unwrap(), 2);
//! ```
//!
//! Tests can use [`Runtime::deterministic`]: one thread, driven by the test,
//! with a seeded choice of which runnable actor goes next.

mod blocking;
mod groups;
mod mailbox;
mod names;
mod process;
mod reply;
mod runtime;
mod supervisor;
mod table;
mod timers;

pub use names::{Addr, RegisterError};
pub use process::{ActorRef, Ctx};
pub use reply::ReplyTo;
pub use runtime::{Config, Runtime, RuntimeStats};
pub use supervisor::{
    ChildSpec, ChildStatus, DynamicSupervisor, PartitionSupervisor, Partitions, Restart,
    StartError, Strategy, Supervisor, SupervisorActor, SupervisorHandle, SupervisorMsg,
    SupervisorState, SupervisorStatus,
};
pub use table::{Table, TableReader};
pub use timers::TimerRef;

use std::fmt;
use std::sync::Arc;

/// An isolated unit of state driven by messages, one at a time.
///
/// `started` runs once before the first message; after a supervisor restart
/// the actor is a fresh value, so init work belongs there. `stopped` runs on
/// every exit — clean, stopped, or crashed — with the reason.
pub trait Actor: Sized + Send + 'static {
    /// The message type this actor's mailbox accepts.
    type Msg: Send + 'static;

    fn started(&mut self, _ctx: &mut Ctx<Self>) {}

    /// Handle one message. A panic here crashes this actor only.
    fn handle(&mut self, msg: Self::Msg, ctx: &mut Ctx<Self>) -> Flow;

    /// No message arrived within the timeout set by
    /// [`Ctx::set_idle_timeout`]. A session actor returns [`Flow::stop`]
    /// here to expire.
    fn idle(&mut self, _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }

    /// A process this actor monitors ([`Ctx::monitor`]) exited.
    fn down(&mut self, _down: Down, _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }

    /// A linked process exited while this actor traps exits
    /// ([`Ctx::trap_exits`]). Without trapping, a linked process's abnormal
    /// exit stops this actor with [`ExitReason::Linked`] and a normal one is
    /// ignored — this callback is never called.
    fn exit_signal(&mut self, _from: Pid, _reason: ExitReason, _ctx: &mut Ctx<Self>) -> Flow {
        Flow::Continue
    }

    /// Runs once on exit, after the last message. Release resources here.
    fn stopped(&mut self, _reason: &ExitReason, _ctx: &mut Ctx<Self>) {}
}

/// What an actor does after a message.
#[must_use = "return the flow from handle"]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Keep running.
    Continue,
    /// Keep running, but give back the buffers this actor's turns grew —
    /// for an actor about to sit idle for a long time after a burst.
    Hibernate,
    /// Exit with this reason; queued messages are dropped.
    Stop(ExitReason),
}

impl Flow {
    /// Exit with [`ExitReason::Normal`].
    pub fn stop() -> Flow {
        Flow::Stop(ExitReason::Normal)
    }
}

/// Why an actor exited. `Normal` and `Shutdown` are clean exits; the rest are
/// abnormal (what [`Restart::Transient`] restarts on).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExitReason {
    /// The actor returned [`Flow::stop`].
    Normal,
    /// Stopped from outside ([`ActorRef::stop`], a supervisor, shutdown).
    Shutdown,
    /// [`ActorRef::kill`].
    Killed,
    /// A callback panicked. The panic message, truncated to 240 bytes.
    Crashed(String),
    /// The actor gave up with an error of its own.
    Error(String),
    /// A linked process exited abnormally and this actor was not trapping
    /// exits.
    Linked { pid: Pid, reason: Box<ExitReason> },
    /// The process to link or monitor did not exist.
    NoProc,
}

impl ExitReason {
    /// Anything but `Normal` or `Shutdown`.
    pub fn is_abnormal(&self) -> bool {
        !matches!(self, ExitReason::Normal | ExitReason::Shutdown)
    }
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExitReason::Normal => f.write_str("normal"),
            ExitReason::Shutdown => f.write_str("shutdown"),
            ExitReason::Killed => f.write_str("killed"),
            ExitReason::Crashed(msg) => write!(f, "crashed: {msg}"),
            ExitReason::Error(msg) => write!(f, "error: {msg}"),
            ExitReason::Linked { pid, reason } => write!(f, "linked {pid} exited: {reason}"),
            ExitReason::NoProc => f.write_str("noproc"),
        }
    }
}

/// A process id, unique within its runtime. Displays as `<n>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pid(u64);

impl Pid {
    pub(crate) fn new(n: u64) -> Pid {
        Pid(n)
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{}>", self.0)
    }
}

/// A monitor set with [`Ctx::monitor`]; [`MonitorRef::demonitor`] stops it.
#[derive(Clone, Debug)]
pub struct MonitorRef {
    id: u64,
    active: Arc<std::sync::atomic::AtomicBool>,
}

impl MonitorRef {
    pub(crate) fn new(id: u64) -> MonitorRef {
        MonitorRef {
            id,
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    /// No `down` will be delivered for this monitor after this returns.
    pub fn demonitor(&self) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

impl PartialEq for MonitorRef {
    fn eq(&self, other: &MonitorRef) -> bool {
        self.id == other.id
    }
}

impl Eq for MonitorRef {}

/// A monitored process exited: delivered to [`Actor::down`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Down {
    pub monitor: MonitorRef,
    pub pid: Pid,
    pub reason: ExitReason,
}

/// Scheduling state of a live actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorState {
    /// Waiting for a message.
    Idle,
    /// Runnable, waiting for a worker.
    Scheduled,
    /// On a worker now.
    Running,
}

/// A point-in-time view of one live actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorStatus {
    pub pid: Pid,
    pub name: Option<String>,
    pub state: ActorState,
    /// Accepted and not yet handled.
    pub mailbox_len: usize,
    pub mailbox_cap: usize,
    /// Messages handled so far.
    pub messages: u64,
    /// Turns the watchdog caught running past its threshold.
    pub long_turns: u64,
    /// Runs on the blocking pool ([`Opts::blocking`]).
    pub blocking: bool,
}

/// Spawn options: a name for introspection and the mailbox capacity.
#[derive(Clone, Debug)]
pub struct Opts {
    name: Option<Arc<str>>,
    mailbox: usize,
    blocking: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            name: None,
            mailbox: 1024,
            blocking: false,
        }
    }
}

impl Opts {
    pub fn new() -> Opts {
        Opts::default()
    }

    /// Shown in [`Runtime::snapshot`] and `/__actors`.
    pub fn name(mut self, name: &str) -> Opts {
        self.name = Some(Arc::from(name));
        self
    }

    /// Run this actor's turns on the blocking pool (a dirty scheduler), so
    /// its handlers may block — on a database, a socket, a blocking `ask`.
    /// Costs a thread hand-off per turn; use it for actors that wait, not
    /// for hot message paths.
    pub fn blocking(mut self) -> Opts {
        self.blocking = true;
        self
    }

    /// Mailbox capacity (default 1024, minimum 1). A `tell` against a full
    /// mailbox fails at once with [`TellError::Full`].
    pub fn mailbox(mut self, cap: usize) -> Opts {
        self.mailbox = cap.max(1);
        self
    }
}

/// Why [`ActorRef::tell`] failed. Carries the message back.
pub enum TellError<M> {
    /// Mailbox at capacity: retry later or shed load.
    Full(M),
    /// The actor has exited.
    Dead(M),
}

impl<M> TellError<M> {
    pub fn into_inner(self) -> M {
        match self {
            TellError::Full(msg) | TellError::Dead(msg) => msg,
        }
    }

    pub fn is_full(&self) -> bool {
        matches!(self, TellError::Full(_))
    }

    pub fn is_dead(&self) -> bool {
        matches!(self, TellError::Dead(_))
    }
}

impl<M> fmt::Debug for TellError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TellError::Full(_) => "Full(..)",
            TellError::Dead(_) => "Dead(..)",
        })
    }
}

impl<M> fmt::Display for TellError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TellError::Full(_) => "actor mailbox is full",
            TellError::Dead(_) => "actor has exited",
        })
    }
}

impl<M> std::error::Error for TellError<M> {}

/// Why [`ActorRef::ask`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskError {
    /// Mailbox at capacity; the request was never queued.
    Full,
    /// The actor had already exited.
    Dead,
    /// No reply within the timeout.
    Timeout,
    /// The actor dropped the [`ReplyTo`] without answering, or exited with
    /// the request still queued.
    NoReply,
    /// Called from inside a handler, where blocking would hold a scheduler
    /// thread; use [`Ctx::request`].
    WouldBlock,
}

impl fmt::Display for AskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AskError::Full => "actor mailbox is full",
            AskError::Dead => "actor has exited",
            AskError::Timeout => "no reply before the timeout",
            AskError::NoReply => "actor dropped the request without replying",
            AskError::WouldBlock => "ask from inside a handler would block; use Ctx::request",
        })
    }
}

impl std::error::Error for AskError {}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    let mut msg = if let Some(s) = panic.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic (non-string payload)".to_string()
    };
    if msg.len() > 240 {
        // Runs outside catch_unwind: a cut inside a multi-byte char would
        // panic here and lose the exit report.
        let mut cut = 240;
        while !msg.is_char_boundary(cut) {
            cut -= 1;
        }
        msg.truncate(cut);
        msg.push('…');
    }
    msg
}

#[cfg(test)]
mod tests;
